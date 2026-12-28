//! The limit on the file descriptors that the connections of a server take up.

use alloc::{collections::BTreeMap, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use crate::unix_utils::max_open_fds;

/// The limit on the file descriptors of the process that the connections of a server take up.
///
/// It keeps the clients from using them all up, whether they connect many times or send many file
/// descriptors, and those of one user from keeping out those of the others. The server closes the
/// connections that go over it, as the Varlink specification recommends.
#[derive(Debug)]
pub(crate) struct FdLimit {
    total: Arc<Total>,
    /// How many the connections of each user take up, for the users that have connections.
    by_user: BTreeMap<u32, Arc<AtomicUsize>>,
}

impl FdLimit {
    /// The limit of a server that starts to run now.
    pub(crate) fn new() -> Self {
        Self::with_max_fds(max_open_fds())
    }

    /// What counts the file descriptors that another connection of the server takes up, which are
    /// none so far.
    ///
    /// `user` is the ID of the user of its client, if the client has one (see
    /// [`ReadConnection::peer_user`]).
    ///
    /// [`ReadConnection::peer_user`]: super::ReadConnection::peer_user
    pub(crate) fn new_usage(&mut self, user: Option<u32>) -> FdUsage {
        // Only the usage of a connection shares the count of its user.
        self.by_user.retain(|_, num| Arc::strong_count(num) > 1);

        FdUsage {
            num: 0,
            by_user: user.map(|user| self.by_user.entry(user).or_default().clone()),
            total: self.total.clone(),
        }
    }

    /// The limit where the process can have `max_fds` file descriptors open.
    pub(crate) fn with_max_fds(max_fds: usize) -> Self {
        // The rest is for the service. The server serves at least one connection, however few file
        // descriptors there are.
        let max = (max_fds - max_fds / 4).max(FdUsage::CONNECTION);

        Self {
            total: Arc::new(Total {
                max,
                num: AtomicUsize::new(0),
                reached: AtomicBool::new(false),
            }),
            by_user: BTreeMap::new(),
        }
    }

    /// How many more file descriptors all clients together can take up.
    #[cfg(test)]
    pub(crate) fn room(&self) -> usize {
        self.total.room()
    }
}

/// How many file descriptors a half of a connection of a server takes up, which count towards the
/// limit of the server until this is dropped.
///
/// The read half takes up those of the connection itself, and those that its client sent and that
/// the service isn't done with yet. The write half takes up those of the replies that wait for the
/// client to make room for them and, on macOS, the sockets that it sent, which it keeps open until
/// the connection ends.
#[derive(Debug)]
pub(crate) struct FdUsage {
    num: usize,
    /// How many all connections of the same user take up, if the client has a user.
    by_user: Option<Arc<AtomicUsize>>,
    total: Arc<Total>,
}

impl FdUsage {
    /// How many a connection itself can take up: its socket, and the pidfd of its client, which we
    /// keep with the credentials that a service looks up.
    pub(crate) const CONNECTION: usize = 2;

    /// Count `num` more, unless that goes over the limit. The output tells whether it counts them.
    pub(crate) fn add(&mut self, num: usize) -> bool {
        // A server is a single task, so nothing else counts meanwhile.
        if num > self.room() {
            if !self.total.reached.swap(true, Relaxed) {
                warn!(
                    "Reached the limit on the file descriptors of clients, which `RLIMIT_NOFILE` \
                     sets: {} for all of them, and three quarters of what others leave for those \
                     of one user. The server closes the connections that go over it",
                    self.total.max
                );
            }

            return false;
        }
        self.set(self.num + num);

        true
    }

    /// What counts those that the other half of the connection takes up, which are none so far.
    pub(super) fn of_other_half(&self) -> Self {
        Self {
            num: 0,
            by_user: self.by_user.clone(),
            total: self.total.clone(),
        }
    }

    /// How many this counts.
    pub(super) fn num(&self) -> usize {
        self.num
    }

    /// Count `num` in all, even if that goes over the limit.
    pub(super) fn set(&mut self, num: usize) {
        if num == self.num {
            return;
        }
        // If `num` is lower than before, this wraps around, and so do the additions, which makes
        // them subtractions.
        let change = num.wrapping_sub(self.num);
        self.total.num.fetch_add(change, Relaxed);
        if let Some(by_user) = &self.by_user {
            by_user.fetch_add(change, Relaxed);
        }
        self.num = num;
    }

    /// How many more there's room for.
    fn room(&self) -> usize {
        let Some(by_user) = &self.by_user else {
            return self.total.room();
        };
        // The clients of one user can take up three quarters of what those of the others leave.
        let by_user = by_user.load(Relaxed);
        let by_others = self.total.num.load(Relaxed) - by_user;
        let left = self.total.max.saturating_sub(by_others);

        (left - left / 4).saturating_sub(by_user)
    }
}

impl Drop for FdUsage {
    fn drop(&mut self) {
        self.set(0);
    }
}

/// How many file descriptors all connections of a server take up.
#[derive(Debug)]
struct Total {
    max: usize,
    num: AtomicUsize,
    /// Whether a connection reached the limit already.
    reached: AtomicBool,
}

impl Total {
    /// How many more there's room for.
    fn room(&self) -> usize {
        self.max.saturating_sub(self.num.load(Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::iter;

    use super::*;

    #[test]
    fn connections_take_up_three_quarters_of_the_fds_at_most() {
        for (max_fds, num_connections) in [(0, 1), (3, 1), (16, 6), (1024, 384)] {
            let mut limit = FdLimit::with_max_fds(max_fds);
            assert_eq!(
                connect(&mut limit, None).len(),
                num_connections,
                "{max_fds}"
            );
        }
    }

    #[test]
    fn received_fds_take_the_room_of_connections() {
        // This has room for 12.
        let mut limit = FdLimit::with_max_fds(16);
        let mut usage = limit.new_usage(None);
        assert!(usage.add(FdUsage::CONNECTION));
        assert!(!usage.add(11));
        assert!(usage.add(5));
        assert!(usage.add(1));
        assert_eq!(connect(&mut limit, None).len(), 2);

        // Once the service is done with them, they make room again.
        usage.set(FdUsage::CONNECTION);
        assert_eq!(connect(&mut limit, None).len(), 5);
    }

    #[test]
    fn usage_over_the_limit_counts_until_it_ends() {
        let mut limit = FdLimit::with_max_fds(16);
        {
            let mut usage = limit.new_usage(None);
            usage.set(100);
            assert!(!usage.add(1));
            assert!(connect(&mut limit, None).is_empty());
        }

        assert_eq!(connect(&mut limit, None).len(), 6);
    }

    #[test]
    fn each_user_takes_up_three_quarters_of_what_others_leave_at_most() {
        let mut limit = FdLimit::with_max_fds(1024);
        let users: Vec<_> = (0..7).map(|user| connect(&mut limit, Some(user))).collect();
        let num_connections: Vec<_> = users.iter().map(Vec::len).collect();
        assert_eq!(num_connections, [288, 72, 18, 4, 1, 1, 0]);
    }

    #[test]
    fn received_fds_take_the_room_of_connections_of_the_same_user() {
        // This has room for 12, and for 9 of a single user.
        let mut limit = FdLimit::with_max_fds(16);
        let mut usage = limit.new_usage(Some(1));
        assert!(usage.add(FdUsage::CONNECTION));
        assert!(!usage.add(8));
        assert!(usage.add(7));
        assert!(connect(&mut limit, Some(1)).is_empty());
        assert_eq!(connect(&mut limit, Some(2)).len(), 1);

        usage.set(FdUsage::CONNECTION);
        assert_eq!(connect(&mut limit, Some(1)).len(), 3);
    }

    #[test]
    fn users_without_connections_are_forgotten() {
        let mut limit = FdLimit::with_max_fds(1024);
        let _usage = limit.new_usage(Some(0));
        for user in 1..100 {
            assert_eq!(connect(&mut limit, Some(user)).len(), 288);
        }
        assert_eq!(limit.by_user.len(), 2);
    }

    /// As many connections as `limit` has room for, of clients that `user` runs.
    fn connect(limit: &mut FdLimit, user: Option<u32>) -> Vec<FdUsage> {
        iter::from_fn(|| {
            let mut usage = limit.new_usage(user);

            usage.add(FdUsage::CONNECTION).then_some(usage)
        })
        .collect()
    }
}

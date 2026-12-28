//! The limit on the file descriptors that the connections of a server take up.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use crate::unix_utils::max_open_fds;

/// The limit on the file descriptors of the process that the connections of a server take up.
///
/// It keeps the clients from using them all up, whether they connect many times or send many file
/// descriptors. The server closes the connections that go over it, as the Varlink specification
/// recommends.
#[derive(Debug)]
pub(crate) struct FdLimit {
    total: Arc<Total>,
}

impl FdLimit {
    /// The limit of a server that starts to run now.
    pub(crate) fn new() -> Self {
        Self::with_max_fds(max_open_fds())
    }

    /// What counts the file descriptors that another connection of the server takes up, which are
    /// none so far.
    pub(crate) fn new_usage(&self) -> FdUsage {
        FdUsage {
            num: 0,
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
        }
    }

    /// How many more file descriptors the clients can take up.
    #[cfg(test)]
    pub(crate) fn room(&self) -> usize {
        self.total.room()
    }
}

/// How many file descriptors a connection of a server takes up, which counts towards the limit of
/// the server until this is dropped.
///
/// These are those of the connection itself, and those that its client sent and that the service
/// isn't done with yet.
#[derive(Debug)]
pub(crate) struct FdUsage {
    num: usize,
    total: Arc<Total>,
}

impl FdUsage {
    /// How many a connection itself can take up: its socket, and the pidfd of its client, which we
    /// keep with the credentials that a service looks up.
    pub(crate) const CONNECTION: usize = 2;

    /// Count `num` more, unless that goes over the limit. The output tells whether it counts them.
    pub(crate) fn add(&mut self, num: usize) -> bool {
        // A server is a single task, so nothing else counts meanwhile.
        if num > self.total.room() {
            if !self.total.reached.swap(true, Relaxed) {
                warn!(
                    "Reached the limit of {} file descriptors for clients, which `RLIMIT_NOFILE` \
                     sets. The server closes the connections that go over it",
                    self.total.max
                );
            }

            return false;
        }
        self.set(self.num + num);

        true
    }

    /// Count `num` in all, even if that goes over the limit.
    pub(super) fn set(&mut self, num: usize) {
        if num > self.num {
            self.total.num.fetch_add(num - self.num, Relaxed);
        } else if num < self.num {
            self.total.num.fetch_sub(self.num - num, Relaxed);
        }
        self.num = num;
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
            let limit = FdLimit::with_max_fds(max_fds);
            assert_eq!(connect(&limit).len(), num_connections, "{max_fds}");
        }
    }

    #[test]
    fn received_fds_take_the_room_of_connections() {
        // This has room for 12.
        let limit = FdLimit::with_max_fds(16);
        let mut usage = limit.new_usage();
        assert!(usage.add(FdUsage::CONNECTION));
        assert!(!usage.add(11));
        assert!(usage.add(5));
        assert!(usage.add(1));
        assert_eq!(connect(&limit).len(), 2);

        // Once the service is done with them, they make room again.
        usage.set(FdUsage::CONNECTION);
        assert_eq!(connect(&limit).len(), 5);
    }

    #[test]
    fn usage_over_the_limit_counts_until_it_ends() {
        let limit = FdLimit::with_max_fds(16);
        {
            let mut usage = limit.new_usage();
            usage.set(100);
            assert!(!usage.add(1));
            assert!(connect(&limit).is_empty());
        }

        assert_eq!(connect(&limit).len(), 6);
    }

    /// As many connections as `limit` has room for.
    fn connect(limit: &FdLimit) -> Vec<FdUsage> {
        iter::from_fn(|| {
            let mut usage = limit.new_usage();

            usage.add(FdUsage::CONNECTION).then_some(usage)
        })
        .collect()
    }
}

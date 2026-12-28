//! Unit tests for how the file descriptors of the replies count towards the limit of the server:
//! those that wait for the client to make room for them and, on macOS, the sockets that were sent.

#![cfg(test)]

use crate::{
    Fd, Reply,
    connection::{Connection, FdLimit},
    test_utils::{
        fds::{fd, file},
        mock_socket::MockSocket,
    },
};
use core::pin::pin;
use futures_util::FutureExt;
use std::sync::Arc;

/// They count even once the flush that waits is dropped. They keep their room then, even if others
/// came meanwhile and leave less for the clients of the same user.
#[tokio::test]
async fn fds_count_until_the_client_makes_room_for_them() {
    // This has room for 12, and for 9 of a single user.
    let mut limit = FdLimit::with_max_fds(16);
    let mut conn = Connection::new(MockSocket::with_responses(&[]).writing_in_chunks(2));
    conn.set_fd_usage(limit.new_usage(Some(1)));
    enqueue_replies(&mut conn, &[0, 4, 3]);

    assert!(conn.flush_to_client().now_or_never().is_none());
    assert_eq!(limit.room(), 3);
    // They count towards the share of the client's user as well.
    assert!(!limit.new_usage(Some(1)).add(1));
    let mut other = limit.new_usage(Some(2));
    assert!(other.add(3));
    assert!(conn.flush_to_client().now_or_never().is_none());
    assert_eq!(limit.room(), 0);

    conn.flush_to_client().await.unwrap();
    assert_eq!(conn.write().write_half().fds_written().len(), 2);
    assert_eq!(limit.room(), 7);
}

/// Those of each reply count no longer once they went, even if the client has yet to make room for
/// the rest of the reply.
#[test]
fn fds_count_no_longer_once_they_went() {
    let mut limit = FdLimit::with_max_fds(16);
    // The client makes room for two bytes of the replies at a time, each of which has three.
    let mut conn = Connection::new(MockSocket::with_responses(&[]).writing_in_chunks(2));
    conn.set_fd_usage(limit.new_usage(None));
    enqueue_replies(&mut conn, &[0, 4, 3]);

    let mut flush = pin!(conn.flush_to_client());
    let mut rooms = vec![];
    while flush.as_mut().now_or_never().is_none() {
        rooms.push(limit.room());
    }
    assert_eq!(rooms, [3, 7, 7, 10]);
}

/// Those that a connection has left to write when a server starts to serve it count too, even if
/// they go over the limit.
#[tokio::test]
async fn fds_that_a_connection_has_left_to_write_already_count() {
    let mut limit = FdLimit::with_max_fds(16);
    let mut conn = Connection::new(MockSocket::with_responses(&[]).writing_in_chunks(2));
    enqueue_replies(&mut conn, &[0, 20]);

    conn.set_fd_usage(limit.new_usage(None));
    assert_eq!(limit.room(), 0);
    conn.flush_to_client().await.unwrap();
    assert_eq!(conn.write().write_half().fds_written().len(), 1);
    assert_eq!(limit.room(), 10);
}

/// They don't count if the client has room for them. The flush is done once they went: it doesn't
/// flush the socket again, which may have the server wait.
#[test]
fn fds_that_go_at_once_dont_count() {
    let mut limit = FdLimit::with_max_fds(16);
    let mut conn = Connection::new(MockSocket::with_responses(&[]).waiting_to_flush_again());
    conn.set_fd_usage(limit.new_usage(None));
    enqueue_replies(&mut conn, &[20]);

    conn.flush_to_client().now_or_never().unwrap().unwrap();
    assert_eq!(conn.write().write_half().fds_written().len(), 1);
    assert_eq!(limit.room(), 10);
}

/// They don't count either if the client has room for them, but the runtime has the server wait
/// until other tasks have run: they go at once all the same.
#[test]
fn fds_that_the_client_has_room_for_dont_count() {
    let mut limit = FdLimit::with_max_fds(16);
    let mut conn = Connection::new(MockSocket::with_responses(&[]).waiting_for_other_tasks());
    conn.set_fd_usage(limit.new_usage(None));
    let mut others = limit.new_usage(None);
    assert!(others.add(10));
    enqueue_replies(&mut conn, &[1]);

    conn.flush_to_client().now_or_never().unwrap().unwrap();
    assert_eq!(conn.write().write_half().fds_written().len(), 1);
}

/// On macOS, sockets count until the connection ends, as it holds on to those that it sent, even
/// for the next server that serves the connection.
#[test]
fn sent_sockets_count_as_long_as_they_stay_open() {
    let mut limit = FdLimit::with_max_fds(16);
    let mut conn = Connection::new(MockSocket::with_responses(&[]).writing_in_chunks(2));
    conn.set_fd_usage(limit.new_usage(None));
    for _ in 0..2 {
        enqueue_reply(&mut conn, vec![file().into(), fd().into()]);
    }

    let mut rooms = vec![];
    {
        let mut flush = pin!(conn.flush_to_client());
        while flush.as_mut().now_or_never().is_none() {
            rooms.push(limit.room());
        }
    }
    let mut next_limit = FdLimit::with_max_fds(16);
    conn.set_fd_usage(next_limit.new_usage(None));
    rooms.push(next_limit.room());
    // While the second reply waits, while the rest of it does, and for the next server.
    let expected = if cfg!(target_os = "macos") {
        [7, 8, 8]
    } else {
        [8, 10, 10]
    };
    assert_eq!(rooms, expected);
}

/// On macOS, a reply isn't sent if there's no room to hold on to all of its sockets.
#[test]
fn sockets_are_sent_only_if_there_is_room_to_hold_them() {
    let mut limit = FdLimit::with_max_fds(16);
    let mut conn = Connection::new(MockSocket::with_responses(&[]));
    conn.set_fd_usage(limit.new_usage(None));
    let mut num_sent = 0;
    for _ in 0..5 {
        enqueue_reply(&mut conn, (0..3).map(|_| fd().into()).collect());
        if conn.flush().now_or_never().unwrap().is_err() {
            break;
        }
        num_sent += 1;
    }

    // This has room for ten.
    let expected = if cfg!(target_os = "macos") { 3 } else { 5 };
    assert_eq!(num_sent, expected);
    assert_eq!(conn.write().write_half().fds_written().len(), expected);
}

/// One that several replies share takes up the room of one, whether they wait or, on macOS, the
/// connection holds on to it.
#[test]
fn shared_fd_counts_once() {
    let mut limit = FdLimit::with_max_fds(16);
    // The client makes room for the first reply only.
    let mut conn = Connection::new(MockSocket::with_responses(&[]).stalling_after(3));
    conn.set_fd_usage(limit.new_usage(None));
    // This leaves room for one.
    let mut others = limit.new_usage(None);
    assert!(others.add(9));
    let shared = Arc::new(fd());
    for _ in 0..3 {
        enqueue_reply(&mut conn, vec![shared.clone().into()]);
    }

    assert!(conn.flush_to_client().now_or_never().is_none());
    assert_eq!(conn.write().write_half().fds_written().len(), 1);
    assert_eq!(limit.room(), 0);
    let mut next_limit = FdLimit::with_max_fds(16);
    conn.set_fd_usage(next_limit.new_usage(None));
    assert_eq!(next_limit.room(), 9);
}

/// Enqueue a reply for each number in `num_fds`, along with that many files.
fn enqueue_replies(conn: &mut Connection<MockSocket>, num_fds: &[usize]) {
    for num_fds in num_fds {
        enqueue_reply(conn, (0..*num_fds).map(|_| file().into()).collect());
    }
}

/// Enqueue a reply along with `fds`.
fn enqueue_reply(conn: &mut Connection<MockSocket>, fds: Vec<Fd<'static>>) {
    conn.enqueue(&Reply::<()>::new(None), fds).unwrap();
}

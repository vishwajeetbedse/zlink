//! The limit of `fd_limit.rs` in builds without `std`, whose connections have no file descriptors,
//! so that there's nothing to count.

/// No limit.
#[derive(Debug)]
pub(crate) struct FdLimit;

impl FdLimit {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn new_usage(&mut self, _user: Option<u32>) -> FdUsage {
        FdUsage
    }
}

/// What a connection takes up of [`FdLimit`]: nothing.
#[derive(Debug)]
pub(crate) struct FdUsage;

impl FdUsage {
    pub(crate) const CONNECTION: usize = 0;

    pub(crate) fn add(&mut self, _num: usize) -> bool {
        true
    }
}

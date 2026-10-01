mod http;
mod stdio;

pub use http::BoundedHttpClient;
pub use stdio::{BoundedIo, OwnedStdio};

pub const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;

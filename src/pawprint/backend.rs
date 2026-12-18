//! How the program talks to a Pawprint, behind two small traits so that the real Bluetooth link, a simulator and the tests all go
//! through the same manager.

use futures_util::future::BoxFuture;

/// A Pawprint heard while scanning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Upper case, with colons.
    pub addr: String,
    /// `None` when the system only remembers the device and is not hearing it now.
    pub rssi: Option<i16>,
}

impl Found {
    /// Heard just now, not merely remembered.
    pub fn fresh(&self) -> bool {
        self.rssi.is_some_and(|r| r > -120)
    }
}

pub enum LinkEvent {
    /// A notification from the Pawprint.
    Data(Vec<u8>),
    /// The link is gone, and why.
    Down(String),
}

pub trait Backend: Send + Sync + 'static {
    /// "bluetooth" or "simulator", shown on the page.
    fn name(&self) -> &'static str;
    /// Listens for Pawprints for about `secs` seconds. Only Pawprints are returned (never a Coyote or anything else).
    fn scan(&self, secs: f32) -> BoxFuture<'_, Result<Vec<Found>, String>>;
    /// Connects and starts the notifications. The vendor's first command is for the caller to write.
    fn connect<'a>(&'a self, addr: &'a str) -> BoxFuture<'a, Result<Box<dyn Link>, String>>;
}

pub trait Link: Send {
    /// Waits for the next notification, or says the link is down. Safe to drop and call again.
    fn next(&mut self) -> BoxFuture<'_, LinkEvent>;
    /// A command, without a response.
    fn write<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), String>>;
    /// Whether the system still says the device is connected.
    fn alive(&mut self) -> BoxFuture<'_, bool>;
    /// The signal strength the system last had for the device, if it has one (kept for the log of a drop).
    fn rssi(&mut self) -> BoxFuture<'_, Option<i16>> {
        Box::pin(async { None })
    }
    fn close(&mut self) -> BoxFuture<'_, ()>;
}

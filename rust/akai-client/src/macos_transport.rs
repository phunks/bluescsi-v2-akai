//! Optional macOS BlueSCSI CDC device helpers. The caller owns I/O scheduling.
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

/// Find the sole `/dev/cu.usbmodem*` device by name.
///
/// Returns `NotFound` if none match and `AlreadyExists` if multiple devices match.
pub fn usb_serial_port() -> io::Result<PathBuf> {
    let mut ports = fs::read_dir("/dev")?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b"cu.usbmodem")
        })
        .map(|entry| entry.path());
    match (ports.next(), ports.next()) {
        (Some(path), None) => Ok(path),
        (None, _) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No BlueSCSI USB serial port found",
        )),
        _ => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Multiple USB modem ports found; connect only the BlueSCSI port to sync",
        )),
    }
}

/// An exclusively opened, nonblocking raw CDC port.
pub struct RawPort {
    file: File,
    original: Option<libc::termios>,
    drop_dtr: bool,
}

impl RawPort {
    /// Open the device exclusively for nonblocking raw I/O, assert DTR, and
    /// discard pending input. The original terminal settings are restored on drop.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(path)?;
        let fd = file.as_raw_fd();
        // SAFETY: the file owns a live fd and tcgetattr initializes the termios.
        let mut original = unsafe { std::mem::zeroed() };
        status(unsafe { libc::tcgetattr(fd, &mut original) })?;
        status(unsafe { libc::ioctl(fd, libc::TIOCEXCL as _) })?;
        let port = Self {
            file,
            original: Some(original),
            drop_dtr: false,
        };
        let mut raw = original;
        // SAFETY: raw is initialized; the ioctls operate on port's live fd.
        unsafe {
            libc::cfmakeraw(&mut raw);
            status(libc::tcsetattr(fd, libc::TCSANOW, &raw))?;
            let dtr = libc::TIOCM_DTR;
            status(libc::ioctl(fd, libc::TIOCMBIS as _, &dtr))?;
            status(libc::tcflush(fd, libc::TCIFLUSH))?;
        }
        Ok(port)
    }

    /// Wrap an existing stream without configuring or restoring tty attributes.
    pub fn from_stream(file: File) -> Self {
        Self {
            file,
            original: None,
            drop_dtr: false,
        }
    }

    /// Borrow the underlying file for I/O and readiness polling.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Set whether a port opened by [`Self::open`] explicitly deasserts DTR on drop.
    pub fn set_drop_dtr(&mut self, drop_dtr: bool) {
        self.drop_dtr = drop_dtr;
    }

    /// Return the configured DTR teardown flag (false by default).
    pub fn drops_dtr(&self) -> bool {
        self.drop_dtr
    }
}

impl Drop for RawPort {
    fn drop(&mut self) {
        let Some(original) = self.original.as_ref() else {
            return;
        };
        let fd = self.file.as_raw_fd();
        // SAFETY: the file is still open and original is a saved termios.
        unsafe {
            if self.drop_dtr {
                let dtr = libc::TIOCM_DTR;
                libc::ioctl(fd, libc::TIOCMBIC as _, &dtr);
            }
            libc::tcsetattr(fd, libc::TCSANOW, original);
        }
    }
}

fn status(value: libc::c_int) -> io::Result<()> {
    if value == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

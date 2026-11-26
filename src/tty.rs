//! The local terminal: raw mode and size.

use std::io;

use anyhow::{Result, bail};

/// Fail unless stdin and stdout are both a terminal.
pub fn ensure_terminal() -> Result<()> {
    // SAFETY: isatty only inspects the descriptor.
    if unsafe { libc::isatty(0) != 1 || libc::isatty(1) != 1 } {
        bail!("stdin and stdout must be a terminal");
    }
    Ok(())
}

/// Raw mode on stdin until this is dropped, including by a panic unwinding.
pub struct RawMode {
    saved: libc::termios,
}

impl RawMode {
    pub fn enter() -> Result<RawMode> {
        ensure_terminal()?;
        // SAFETY: termios is plain data, and fd 0 is a terminal (checked above).
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Err(io::Error::last_os_error().into());
            }
            let saved = t;
            libc::cfmakeraw(&mut t);
            if libc::tcsetattr(0, libc::TCSANOW, &t) != 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(RawMode { saved })
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: restoring settings read from the same descriptor.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.saved);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

pub fn size() -> Result<Size> {
    // SAFETY: winsize is plain data; TIOCGWINSZ only fills it in.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Size {
            cols: ws.ws_col,
            rows: ws.ws_row,
            xpixel: ws.ws_xpixel,
            ypixel: ws.ws_ypixel,
        })
    }
}

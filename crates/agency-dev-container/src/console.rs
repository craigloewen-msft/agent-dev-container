//! Host terminal handling for interactive sessions.
//!
//! On Windows the console is switched to VT mode in both directions so that keystrokes
//! (including Ctrl+C, arrows and bracketed paste) reach the container verbatim and the
//! container's escape sequences are rendered by the terminal.

#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(not(windows))]
pub(crate) use fallback::*;

#[cfg(windows)]
mod windows {
    use std::io;
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, PeekConsoleInputW,
        ReadConsoleInputW, ReadConsoleW, SetConsoleMode, CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO,
        DISABLE_NEWLINE_AUTO_RETURN, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        INPUT_RECORD, KEY_EVENT, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    #[derive(Clone, Copy)]
    struct Handle(HANDLE);
    // SAFETY: console handles are process-wide and usable from any thread.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}

    fn console(id: STD_HANDLE) -> Option<(Handle, CONSOLE_MODE)> {
        // SAFETY: plain Win32 queries on the process's standard handles.
        unsafe {
            let h = GetStdHandle(id);
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut mode = 0;
            (GetConsoleMode(h, &mut mode) != 0).then_some((Handle(h), mode))
        }
    }

    /// The process's console, if stdin and/or stdout are attached to one.
    pub(crate) struct Terminal {
        input: Option<(Handle, CONSOLE_MODE)>,
        output: Option<(Handle, CONSOLE_MODE)>,
    }

    impl Terminal {
        pub(crate) fn detect() -> Self {
            Self { input: console(STD_INPUT_HANDLE), output: console(STD_OUTPUT_HANDLE) }
        }

        pub(crate) fn output_is_console(&self) -> bool {
            self.output.is_some()
        }

        /// Visible window size as `(cols, rows)`.
        pub(crate) fn size(&self) -> Option<(u16, u16)> {
            let (h, _) = self.output?;
            // SAFETY: CONSOLE_SCREEN_BUFFER_INFO is plain data filled in by the call.
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
            if unsafe { GetConsoleScreenBufferInfo(h.0, &mut info) } == 0 {
                return None;
            }
            let w = info.srWindow;
            let cols = (w.Right - w.Left + 1).max(1) as u16;
            let rows = (w.Bottom - w.Top + 1).max(1) as u16;
            Some((cols, rows))
        }

        /// Switches the console to raw VT mode until the guard is dropped.
        pub(crate) fn enter_raw(&self) -> RawMode {
            let input = self.input.map(|(h, mode)| {
                let raw = (mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                    | ENABLE_VIRTUAL_TERMINAL_INPUT;
                // SAFETY: setting the mode of a console handle we own.
                unsafe { SetConsoleMode(h.0, raw) };
                (h, mode)
            });
            let output = self.output.map(|(h, mode)| {
                let vt = mode
                    | ENABLE_PROCESSED_OUTPUT
                    | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                    | DISABLE_NEWLINE_AUTO_RETURN;
                // SAFETY: as above. Older consoles reject DISABLE_NEWLINE_AUTO_RETURN.
                unsafe {
                    if SetConsoleMode(h.0, vt) == 0 {
                        SetConsoleMode(h.0, vt & !DISABLE_NEWLINE_AUTO_RETURN);
                    }
                }
                (h, mode)
            });
            RawMode { input, output }
        }

        pub(crate) fn reader(&self) -> Option<ConsoleReader> {
            self.input.map(|(h, _)| ConsoleReader { h, high_surrogate: None })
        }
    }

    /// Restores the console modes captured by [`Terminal::enter_raw`].
    pub(crate) struct RawMode {
        input: Option<(Handle, CONSOLE_MODE)>,
        output: Option<(Handle, CONSOLE_MODE)>,
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            for (h, mode) in [self.input, self.output].into_iter().flatten() {
                // SAFETY: restoring a previously read mode.
                unsafe { SetConsoleMode(h.0, mode) };
            }
        }
    }

    /// Reads keyboard input (as UTF-8 / VT sequences) without blocking indefinitely.
    pub(crate) struct ConsoleReader {
        h: Handle,
        high_surrogate: Option<u16>,
    }

    impl ConsoleReader {
        /// Waits up to `timeout_ms` for typed input. `Ok(None)` means nothing arrived.
        pub(crate) fn read(&mut self, timeout_ms: u32) -> io::Result<Option<Vec<u8>>> {
            // SAFETY: waiting on and peeking a console input handle with valid buffers.
            unsafe {
                if WaitForSingleObject(self.h.0, timeout_ms) != WAIT_OBJECT_0 {
                    return Ok(None);
                }
                let mut records: [INPUT_RECORD; 64] = std::mem::zeroed();
                let mut count = 0u32;
                if PeekConsoleInputW(self.h.0, records.as_mut_ptr(), records.len() as u32, &mut count) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let peeked = &records[..count as usize];
                let has_text = peeked.iter().any(|r| {
                    r.EventType == KEY_EVENT as u16
                        && r.Event.KeyEvent.bKeyDown != 0
                        && r.Event.KeyEvent.uChar.UnicodeChar != 0
                });
                if !has_text {
                    // Focus, mouse, resize or bare modifier events: discard so the
                    // handle stops being signalled. ReadConsoleW would block on them.
                    ReadConsoleInputW(self.h.0, records.as_mut_ptr(), count.max(1), &mut count);
                    return Ok(None);
                }
                let mut buf = [0u16; 2048];
                let mut read = 0u32;
                if ReadConsoleW(self.h.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read, std::ptr::null()) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(self.decode_utf16(&buf[..read as usize])))
            }
        }

        fn decode_utf16(&mut self, units: &[u16]) -> Vec<u8> {
            let mut all: Vec<u16> = self.high_surrogate.take().into_iter().chain(units.iter().copied()).collect();
            if matches!(all.last(), Some(0xD800..=0xDBFF)) {
                self.high_surrogate = all.pop();
            }
            String::from_utf16_lossy(&all).into_bytes()
        }
    }
}

#[cfg(not(windows))]
mod fallback {
    use std::io;

    pub(crate) struct Terminal;
    pub(crate) struct RawMode;
    pub(crate) struct ConsoleReader;

    impl Terminal {
        pub(crate) fn detect() -> Self {
            Terminal
        }
        pub(crate) fn output_is_console(&self) -> bool {
            false
        }
        pub(crate) fn size(&self) -> Option<(u16, u16)> {
            None
        }
        pub(crate) fn enter_raw(&self) -> RawMode {
            RawMode
        }
        pub(crate) fn reader(&self) -> Option<ConsoleReader> {
            None
        }
    }

    impl ConsoleReader {
        pub(crate) fn read(&mut self, _timeout_ms: u32) -> io::Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }
}

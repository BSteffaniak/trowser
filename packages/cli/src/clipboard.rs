//! Copies to the clipboard of the terminal (OSC 52), between frames.

use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use bmux_tui::clipboard::osc52_copy;

/// Text to copy: the last one wins.
#[derive(Debug, Clone, Default)]
pub struct Clipboard(Arc<Mutex<Option<Vec<u8>>>>);

impl Clipboard {
    /// Copies `text` once the next frame is written.
    pub fn copy(&self, text: &str) {
        if let Some(sequence) = osc52_copy(text) {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(sequence);
        }
    }

    /// A writer for frames that puts what is copied after a flushed frame, so that it never
    /// ends up in the middle of one.
    pub fn writer<W>(&self, inner: W) -> ClipboardWriter<W> {
        ClipboardWriter {
            inner,
            clipboard: self.clone(),
        }
    }
}

/// See [`Clipboard::writer`].
#[derive(Debug)]
pub struct ClipboardWriter<W> {
    inner: W,
    clipboard: Clipboard,
}

impl<W: Write> Write for ClipboardWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()?;
        let copied = {
            let mut waiting = (self.clipboard.0.lock()).unwrap_or_else(PoisonError::into_inner);
            waiting.take()
        };
        if let Some(sequence) = copied {
            self.inner.write_all(&sequence)?;
            self.inner.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::Clipboard;

    #[test]
    fn copies_after_a_frame_and_only_once() {
        let clipboard = Clipboard::default();
        let mut out = Vec::new();
        let mut writer = clipboard.writer(&mut out);
        writer.write_all(b"fra").unwrap();
        clipboard.copy("hi");
        writer.write_all(b"me").unwrap();
        writer.flush().unwrap();
        writer.write_all(b"next").unwrap();
        writer.flush().unwrap();
        assert_eq!(out, b"frame\x1b]52;c;aGk=\x07next");
    }
}

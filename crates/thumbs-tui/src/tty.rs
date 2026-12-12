//! The terminal, for ratatui, with two changes, both things the client
//! already knows.  Where the cursor is: an inline viewport asks the terminal
//! when it's made, and the live area is remade whenever its height changes,
//! but once the keyboard stream is reading stdin, the terminal's answer can
//! land there instead and the ask times out.  And its size: crossterm opens
//! `/dev/tty` for every ask, ratatui asks on every frame, and inside the
//! client that open can take most of a second, which held up the next key.
//! The size is asked once and then follows the terminal's resize events.

use std::io::{self, Stdout, stdout};

use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};

pub struct Tty {
    inner: CrosstermBackend<Stdout>,
    /// Where the cursor is, when the client knows; else the terminal is asked.
    pub known: Option<Position>,
    /// The terminal's size, as last asked or told by a resize.
    size: Size,
}

impl Tty {
    /// The terminal at `size`, or at the size it says when there's none.
    pub fn new(known: Option<Position>, size: Option<Size>) -> io::Result<Tty> {
        let size = match size {
            Some(s) => s,
            None => crossterm::terminal::size().map(|(w, h)| Size::new(w, h))?,
        };
        Ok(Tty {
            inner: CrosstermBackend::new(stdout()),
            known,
            size,
        })
    }

    /// The size a resize event gave.
    pub fn resized(&mut self, width: u16, height: u16) {
        self.size = Size::new(width, height);
    }
}

impl Backend for Tty {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        match self.known {
            Some(p) => Ok(p),
            None => self.inner.get_cursor_position(),
        }
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let p = position.into();
        self.known = Some(p);
        self.inner.set_cursor_position(p)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        Ok(self.size)
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_is_what_it_was_told_until_a_resize() {
        let mut t = Tty::new(None, Some(Size::new(100, 30))).unwrap();
        assert_eq!(t.size().unwrap(), Size::new(100, 30));
        t.resized(70, 20);
        assert_eq!(t.size().unwrap(), Size::new(70, 20));
    }
}

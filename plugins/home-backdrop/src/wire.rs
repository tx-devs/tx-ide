//! The messages between home and a backdrop provider, and their bytes. On the pipe a message is
//! its length, a little-endian `u32`, then that many bytes: a tag, then its fields, integers
//! little-endian. Home sends [`Request`]s, the provider [`Answer`]s; [`VERSION`] changes with
//! any change to either. What comes from the other side is checked as it is read: a malformed
//! message is an error, never a panic.

use std::io::{self, Read, Write};
use std::time::Duration;

use ratatui::buffer::Cell;
use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};

use crate::Mask;

pub const VERSION: u32 = 1;

/// The longest message read: a frame of a 1000×1000 pane is under 15 MB.
const LONGEST: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// The first message; answered with [`Answer::Hello`], then [`Answer::Theme`].
    Hello { version: u32 },
    /// Answered with [`Answer::Frame`] of the same `sequence`.
    Paint(Paint),
    /// Not answered.
    Mouse(MouseEvent),
    /// The next theme, or off after the last: answered with [`Answer::Theme`].
    Next,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Paint {
    pub sequence: u32,
    pub elapsed: Duration,
    pub logo: Option<Rect>,
    /// Its area is the area to paint.
    pub text: Mask,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Hello {
        version: u32,
    },
    /// The theme now shown; `None` is off.
    Theme(Option<Shown>),
    /// The painted area, row by row.
    Frame {
        sequence: u32,
        cells: Vec<Cell>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub name: String,
    pub frames_per_second: u64,
    pub logo_size: (u16, u16),
}

/// Writes one message and flushes it.
pub fn send(output: &mut dyn Write, body: &[u8]) -> io::Result<()> {
    let length = u32::try_from(body.len()).expect("a message under 4 GB");
    output.write_all(&length.to_le_bytes())?;
    output.write_all(body)?;
    output.flush()
}

/// The next message's bytes; `None` when the input ended between two messages.
pub fn receive(input: &mut dyn Read) -> io::Result<Option<Vec<u8>>> {
    let mut length = [0; 4];
    match input.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > LONGEST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a message of {length} bytes"),
        ));
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

const HELLO: u8 = 1;
const PAINT: u8 = 2;
const MOUSE: u8 = 3;
const NEXT: u8 = 4;
const THEME: u8 = 5;
const FRAME: u8 = 6;

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        match self {
            Request::Hello { version } => {
                bytes.push(HELLO);
                bytes.extend(version.to_le_bytes());
            }
            Request::Paint(paint) => {
                bytes.push(PAINT);
                bytes.extend(paint.sequence.to_le_bytes());
                let micros = u64::try_from(paint.elapsed.as_micros()).unwrap_or(u64::MAX);
                bytes.extend(micros.to_le_bytes());
                put_rect(&mut bytes, paint.text.area());
                match paint.logo {
                    Some(logo) => {
                        bytes.push(1);
                        put_rect(&mut bytes, logo);
                    }
                    None => bytes.push(0),
                }
                bytes.extend(paint.text.bits());
            }
            Request::Mouse(event) => {
                bytes.push(MOUSE);
                let (kind, button) = match event.kind {
                    MouseEventKind::Down(button) => (0, button),
                    MouseEventKind::Up(button) => (1, button),
                    MouseEventKind::Drag(button) => (2, button),
                    MouseEventKind::Moved => (3, MouseButton::Left),
                    MouseEventKind::ScrollDown => (4, MouseButton::Left),
                    MouseEventKind::ScrollUp => (5, MouseButton::Left),
                    MouseEventKind::ScrollLeft => (6, MouseButton::Left),
                    MouseEventKind::ScrollRight => (7, MouseButton::Left),
                };
                let button = match button {
                    MouseButton::Left => 0,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                };
                bytes.extend([kind, button]);
                bytes.extend(event.column.to_le_bytes());
                bytes.extend(event.row.to_le_bytes());
                bytes.push(event.modifiers.bits());
            }
            Request::Next => bytes.push(NEXT),
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = Reader { bytes, at: 0 };
        let request = match reader.u8()? {
            HELLO => Request::Hello {
                version: reader.u32()?,
            },
            PAINT => {
                let sequence = reader.u32()?;
                let elapsed = Duration::from_micros(reader.u64()?);
                let area = reader.rect()?;
                let logo = match reader.u8()? {
                    0 => None,
                    1 => Some(reader.rect()?),
                    other => return Err(format!("a logo flag of {other}")),
                };
                let bits = reader.rest().to_vec();
                let text = Mask::from_bits(area, bits)
                    .ok_or_else(|| format!("a mask of the wrong length for {area:?}"))?;
                Request::Paint(Paint {
                    sequence,
                    elapsed,
                    logo,
                    text,
                })
            }
            MOUSE => {
                let (kind, button) = (reader.u8()?, reader.u8()?);
                let button = match button {
                    0 => MouseButton::Left,
                    1 => MouseButton::Right,
                    2 => MouseButton::Middle,
                    other => return Err(format!("mouse button {other}")),
                };
                let kind = match kind {
                    0 => MouseEventKind::Down(button),
                    1 => MouseEventKind::Up(button),
                    2 => MouseEventKind::Drag(button),
                    3 => MouseEventKind::Moved,
                    4 => MouseEventKind::ScrollDown,
                    5 => MouseEventKind::ScrollUp,
                    6 => MouseEventKind::ScrollLeft,
                    7 => MouseEventKind::ScrollRight,
                    other => return Err(format!("mouse event kind {other}")),
                };
                let (column, row) = (reader.u16()?, reader.u16()?);
                let modifiers = KeyModifiers::from_bits_truncate(reader.u8()?);
                Request::Mouse(MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers,
                })
            }
            NEXT => Request::Next,
            other => return Err(format!("request tag {other}")),
        };
        reader.end()?;
        Ok(request)
    }
}

impl Answer {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        match self {
            Answer::Hello { version } => {
                bytes.push(HELLO);
                bytes.extend(version.to_le_bytes());
            }
            Answer::Theme(shown) => {
                bytes.push(THEME);
                if let Some(shown) = shown {
                    let fps = u16::try_from(shown.frames_per_second).unwrap_or(u16::MAX);
                    bytes.extend(fps.to_le_bytes());
                    bytes.extend(shown.logo_size.0.to_le_bytes());
                    bytes.extend(shown.logo_size.1.to_le_bytes());
                    bytes.extend(shown.name.as_bytes());
                }
            }
            Answer::Frame { sequence, cells } => {
                Self::encode_frame(*sequence, cells, &mut bytes);
            }
        }
        bytes
    }

    /// A [`Answer::Frame`] of `cells` into `bytes`, without building the answer first.
    pub fn encode_frame(sequence: u32, cells: &[Cell], bytes: &mut Vec<u8>) {
        bytes.push(FRAME);
        bytes.extend(sequence.to_le_bytes());
        for cell in cells {
            let symbol = cell.symbol().as_bytes();
            let length = u8::try_from(symbol.len()).expect("a cell's symbol is a few bytes");
            bytes.push(length);
            bytes.extend(symbol);
            put_color(bytes, cell.fg);
            put_color(bytes, cell.bg);
            bytes.extend(cell.modifier.bits().to_le_bytes());
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = Reader { bytes, at: 0 };
        let answer = match reader.u8()? {
            HELLO => Answer::Hello {
                version: reader.u32()?,
            },
            THEME if reader.rest_is_empty() => Answer::Theme(None),
            THEME => {
                let frames_per_second = u64::from(reader.u16()?);
                if frames_per_second == 0 {
                    return Err("a theme at 0 frames per second".to_owned());
                }
                let logo_size = (reader.u16()?, reader.u16()?);
                let name = std::str::from_utf8(reader.rest())
                    .map_err(|_| "a theme name that is not UTF-8".to_owned())?
                    .to_owned();
                Answer::Theme(Some(Shown {
                    name,
                    frames_per_second,
                    logo_size,
                }))
            }
            FRAME => {
                let sequence = reader.u32()?;
                let mut cells = Vec::new();
                while !reader.rest_is_empty() {
                    cells.push(reader.cell()?);
                }
                Answer::Frame { sequence, cells }
            }
            other => return Err(format!("answer tag {other}")),
        };
        reader.end()?;
        Ok(answer)
    }
}

fn put_rect(bytes: &mut Vec<u8>, rect: Rect) {
    for value in [rect.x, rect.y, rect.width, rect.height] {
        bytes.extend(value.to_le_bytes());
    }
}

/// The named colours, in the order of their tags after [`RGB`] and [`INDEXED`].
const NAMED: [Color; 16] = [
    Color::Black,
    Color::Red,
    Color::Green,
    Color::Yellow,
    Color::Blue,
    Color::Magenta,
    Color::Cyan,
    Color::Gray,
    Color::DarkGray,
    Color::LightRed,
    Color::LightGreen,
    Color::LightYellow,
    Color::LightBlue,
    Color::LightMagenta,
    Color::LightCyan,
    Color::White,
];
const RESET: u8 = 0;
const RGB: u8 = 1;
const INDEXED: u8 = 2;
const FIRST_NAMED: u8 = 3;

/// Four bytes: a tag, then up to three of value.
fn put_color(bytes: &mut Vec<u8>, color: Color) {
    let encoded = match color {
        Color::Reset => [RESET, 0, 0, 0],
        Color::Rgb(red, green, blue) => [RGB, red, green, blue],
        Color::Indexed(index) => [INDEXED, index, 0, 0],
        named => {
            let position = NAMED
                .iter()
                .position(|known| *known == named)
                .expect("every other colour is named");
            [FIRST_NAMED + position as u8, 0, 0, 0]
        }
    };
    bytes.extend(encoded);
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        let taken = self
            .bytes
            .get(self.at..self.at + count)
            .ok_or_else(|| format!("a message cut short at byte {}", self.at))?;
        self.at += count;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        Ok(self.take(N)?.try_into().expect("N bytes taken"))
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn rect(&mut self) -> Result<Rect, String> {
        Ok(Rect::new(
            self.u16()?,
            self.u16()?,
            self.u16()?,
            self.u16()?,
        ))
    }

    fn color(&mut self) -> Result<Color, String> {
        let [tag, first, second, third] = self.array()?;
        match tag {
            RESET => Ok(Color::Reset),
            RGB => Ok(Color::Rgb(first, second, third)),
            INDEXED => Ok(Color::Indexed(first)),
            named => NAMED
                .get(usize::from(named - FIRST_NAMED))
                .copied()
                .ok_or_else(|| format!("colour tag {named}")),
        }
    }

    fn cell(&mut self) -> Result<Cell, String> {
        let length = usize::from(self.u8()?);
        let symbol = std::str::from_utf8(self.take(length)?)
            .map_err(|_| "a cell symbol that is not UTF-8".to_owned())?;
        let mut cell = Cell::EMPTY;
        cell.set_symbol(symbol);
        cell.fg = self.color()?;
        cell.bg = self.color()?;
        cell.modifier = Modifier::from_bits_truncate(self.u16()?);
        Ok(cell)
    }

    fn rest(&mut self) -> &'a [u8] {
        let rest = &self.bytes[self.at..];
        self.at = self.bytes.len();
        rest
    }

    fn rest_is_empty(&self) -> bool {
        self.at == self.bytes.len()
    }

    fn end(&self) -> Result<(), String> {
        if self.rest_is_empty() {
            Ok(())
        } else {
            Err(format!(
                "{} bytes after a message",
                self.bytes.len() - self.at
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip_request(request: Request) {
        assert_eq!(Request::decode(&request.encode()), Ok(request));
    }

    #[test]
    fn every_request_reads_back() {
        round_trip_request(Request::Hello { version: VERSION });
        round_trip_request(Request::Next);
        let mut text = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 5, 3));
        text[(1, 2)].set_char('x');
        round_trip_request(Request::Paint(Paint {
            sequence: 7,
            elapsed: Duration::from_millis(1500),
            logo: Some(Rect::new(1, 0, 3, 1)),
            text: Mask::of(&text),
        }));
        round_trip_request(Request::Paint(Paint {
            sequence: 0,
            elapsed: Duration::ZERO,
            logo: None,
            text: Mask::empty(Rect::default()),
        }));
        for kind in [
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::Drag(MouseButton::Middle),
            MouseEventKind::Moved,
            MouseEventKind::ScrollRight,
        ] {
            round_trip_request(Request::Mouse(MouseEvent {
                kind,
                column: 300,
                row: 2,
                modifiers: KeyModifiers::SHIFT | KeyModifiers::ALT,
            }));
        }
    }

    #[test]
    fn every_answer_reads_back() {
        let answers = [
            Answer::Hello { version: 9 },
            Answer::Theme(None),
            Answer::Theme(Some(Shown {
                name: "koi".to_owned(),
                frames_per_second: 15,
                logo_size: (40, 6),
            })),
            Answer::Frame {
                sequence: 3,
                cells: Vec::new(),
            },
        ];
        for answer in answers {
            assert_eq!(Answer::decode(&answer.encode()), Ok(answer));
        }
    }

    #[test]
    fn a_frame_keeps_symbols_colours_and_modifiers() {
        let mut cells = vec![Cell::EMPTY; 4];
        cells[0]
            .set_char('▀')
            .set_fg(Color::Rgb(1, 2, 3))
            .set_bg(Color::Indexed(200));
        cells[1].set_symbol("é").set_fg(Color::LightCyan);
        cells[2].set_bg(Color::White).modifier = Modifier::REVERSED | Modifier::DIM;
        let answer = Answer::Frame { sequence: 1, cells };
        assert_eq!(Answer::decode(&answer.encode()), Ok(answer));
    }

    #[test]
    fn malformed_messages_are_errors() {
        assert_eq!(
            Request::decode(&[]),
            Err("a message cut short at byte 0".to_owned())
        );
        assert_eq!(Request::decode(&[99]), Err("request tag 99".to_owned()));
        assert_eq!(
            Request::decode(&[NEXT, 0]),
            Err("1 bytes after a message".to_owned())
        );
        let mut paint = Request::Paint(Paint {
            sequence: 0,
            elapsed: Duration::ZERO,
            logo: None,
            text: Mask::empty(Rect::new(0, 0, 9, 1)),
        })
        .encode();
        paint.pop();
        assert!(
            Request::decode(&paint)
                .unwrap_err()
                .starts_with("a mask of the wrong length")
        );
        assert_eq!(
            Answer::decode(&[FRAME, 0, 0, 0, 0, 1, b'a', 99, 0, 0, 0]),
            Err("colour tag 99".to_owned())
        );
        assert_eq!(
            Answer::decode(&[THEME, 0, 0, 1, 0, 1, 0]),
            Err("a theme at 0 frames per second".to_owned())
        );
        assert_eq!(
            Answer::decode(&[FRAME, 0, 0, 0, 0, 1, 0xff]),
            Err("a cell symbol that is not UTF-8".to_owned())
        );
    }

    #[test]
    fn messages_travel_with_their_length_and_an_end_between_them_is_none() {
        let mut pipe = Vec::new();
        send(&mut pipe, b"one").unwrap();
        send(&mut pipe, b"").unwrap();
        let mut input = pipe.as_slice();
        assert_eq!(receive(&mut input).unwrap(), Some(b"one".to_vec()));
        assert_eq!(receive(&mut input).unwrap(), Some(Vec::new()));
        assert_eq!(receive(&mut input).unwrap(), None);
        let mut cut = &[5u8, 0, 0, 0, b'a'][..];
        assert!(receive(&mut cut).is_err());
        let mut huge = &u32::MAX.to_le_bytes()[..];
        assert!(receive(&mut huge).is_err());
    }
}

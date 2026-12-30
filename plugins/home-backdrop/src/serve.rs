//! The provider's side: [`serve`] answers home's requests with the themes of a [`Catalogue`]
//! until home closes the pipe.

use std::io::{self, BufReader, BufWriter, Read, Write};

use ratatui::buffer::Buffer;

use crate::wire::{self, Answer, Request, Shown, VERSION};
use crate::{Backdrop, Catalogue, next};

/// Serves `catalogue` on `input` and `output` until `input` ends. It starts with
/// `catalogue.start`; `Next` moves on and remembers the choice. A request it cannot read is an
/// error: home stops talking to a provider that answers wrongly anyway.
pub fn serve(catalogue: Catalogue, input: &mut dyn Read, output: &mut dyn Write) -> io::Result<()> {
    let mut input = BufReader::new(input);
    let mut output = BufWriter::new(output);
    let mut current = catalogue.start;
    let mut backdrop = build(&catalogue, current);
    let mut frame = Vec::new();
    while let Some(bytes) = wire::receive(&mut input)? {
        let request = Request::decode(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        match request {
            Request::Hello { .. } => {
                wire::send(&mut output, &Answer::Hello { version: VERSION }.encode())?;
                let shown = shown(&catalogue, current, backdrop.as_deref());
                wire::send(&mut output, &Answer::Theme(shown).encode())?;
            }
            Request::Paint(paint) => {
                let area = paint.text.area();
                let mut buffer = Buffer::empty(area);
                if let Some(backdrop) = backdrop.as_deref_mut() {
                    backdrop.paint(paint.elapsed, area, paint.logo, &paint.text, &mut buffer);
                }
                frame.clear();
                Answer::encode_frame(paint.sequence, &buffer.content, &mut frame);
                wire::send(&mut output, &frame)?;
            }
            Request::Mouse(event) => {
                if let Some(backdrop) = backdrop.as_deref_mut() {
                    backdrop.mouse(event);
                }
            }
            Request::Next => {
                current = next(current, catalogue.themes.len());
                backdrop = build(&catalogue, current);
                (catalogue.remember)(current.map(|index| catalogue.themes[index].0));
                let shown = shown(&catalogue, current, backdrop.as_deref());
                wire::send(&mut output, &Answer::Theme(shown).encode())?;
            }
        }
    }
    Ok(())
}

fn build(catalogue: &Catalogue, current: Option<usize>) -> Option<Box<dyn Backdrop>> {
    current.map(|index| (catalogue.themes[index].1)())
}

fn shown(
    catalogue: &Catalogue,
    current: Option<usize>,
    backdrop: Option<&dyn Backdrop>,
) -> Option<Shown> {
    current.zip(backdrop).map(|(index, backdrop)| Shown {
        name: catalogue.themes[index].0.to_owned(),
        frames_per_second: backdrop.frames_per_second(),
        logo_size: backdrop.logo_size(),
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use ratatui::crossterm::event::MouseEvent;
    use ratatui::layout::Rect;

    use super::*;
    use crate::Mask;
    use crate::wire::Paint;

    struct Flat;

    impl Backdrop for Flat {
        fn frames_per_second(&self) -> u64 {
            12
        }

        fn logo_size(&self) -> (u16, u16) {
            (3, 1)
        }

        fn paint(
            &mut self,
            _: Duration,
            area: Rect,
            _: Option<Rect>,
            text: &Mask,
            buffer: &mut Buffer,
        ) {
            for position in area.positions() {
                buffer[position].set_char(if text.covers(position) { 't' } else { '~' });
            }
        }

        fn mouse(&mut self, _: MouseEvent) {}
    }

    fn flat() -> Box<dyn Backdrop> {
        Box::new(Flat)
    }

    static THEMES: [crate::Theme; 1] = [("flat", flat)];

    /// What `serve` answers to `requests`, and the choices it remembered.
    fn answers(requests: &[Request]) -> (Vec<Answer>, Vec<Option<String>>) {
        let remembered = Rc::new(RefCell::new(Vec::new()));
        let kept = Rc::clone(&remembered);
        let catalogue = Catalogue {
            themes: &THEMES,
            start: Some(0),
            remember: Box::new(move |choice| kept.borrow_mut().push(choice.map(str::to_owned))),
        };
        let mut input = Vec::new();
        for request in requests {
            wire::send(&mut input, &request.encode()).unwrap();
        }
        let mut output = Vec::new();
        serve(catalogue, &mut input.as_slice(), &mut output).unwrap();
        let mut answers = Vec::new();
        let mut output = output.as_slice();
        while let Some(bytes) = wire::receive(&mut output).unwrap() {
            answers.push(Answer::decode(&bytes).unwrap());
        }
        let remembered = remembered.borrow().clone();
        (answers, remembered)
    }

    #[test]
    fn it_greets_paints_over_the_mask_and_cycles_to_off_and_back() {
        let area = Rect::new(0, 0, 2, 1);
        let mut text = Buffer::empty(area);
        text[(1, 0)].set_char('x');
        let paint = |sequence| {
            Request::Paint(Paint {
                sequence,
                elapsed: Duration::ZERO,
                logo: None,
                text: Mask::of(&text),
            })
        };
        let (answers, remembered) = answers(&[
            Request::Hello { version: VERSION },
            paint(4),
            Request::Next,
            paint(5),
            Request::Next,
        ]);
        let flat = Shown {
            name: "flat".to_owned(),
            frames_per_second: 12,
            logo_size: (3, 1),
        };
        let symbols = |answer: &Answer| match answer {
            Answer::Frame { sequence, cells } => (
                *sequence,
                cells
                    .iter()
                    .map(|cell| cell.symbol().to_owned())
                    .collect::<String>(),
            ),
            other => panic!("{other:?} is not a frame"),
        };
        assert_eq!(answers.len(), 6);
        assert_eq!(answers[0], Answer::Hello { version: VERSION });
        assert_eq!(answers[1], Answer::Theme(Some(flat.clone())));
        assert_eq!(symbols(&answers[2]), (4, "~t".to_owned()));
        assert_eq!(answers[3], Answer::Theme(None));
        assert_eq!(
            symbols(&answers[4]),
            (5, "  ".to_owned()),
            "off paints nothing"
        );
        assert_eq!(answers[5], Answer::Theme(Some(flat)));
        assert_eq!(remembered, [None, Some("flat".to_owned())]);
    }

    #[test]
    fn a_request_it_cannot_read_is_an_error() {
        let mut input = Vec::new();
        wire::send(&mut input, &[77]).unwrap();
        let catalogue = Catalogue {
            themes: &THEMES,
            start: None,
            remember: Box::new(|_| {}),
        };
        let error = serve(catalogue, &mut input.as_slice(), &mut Vec::new()).unwrap_err();
        assert_eq!(error.to_string(), "request tag 77");
    }
}

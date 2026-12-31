//! Opt-in inline graphics for interactive 3D views only.
use crate::pixels::{Rgb, SceneCells};
use std::{
    io::{self, Write},
    sync::OnceLock,
};
use tgk_protocol::{
    kitty::{Delete, ImageId, Medium, Pixels, Placement, Quiet, Transmit},
    placeholder::Writer,
    sequence::Framing,
};

static ACTIVE: OnceLock<Framing> = OnceLock::new();

pub fn start() -> io::Result<()> {
    if std::env::var("SYSTEMSCAPE_RENDERER").as_deref() != Ok("tgk") {
        return Ok(());
    }
    // Close the temporary reader before the next crossterm input poll.
    let (tx, _rx) = std::sync::mpsc::channel::<tgk_term::TermEvent>();
    if let Ok(term) = tgk_term::Terminal::open(Default::default(), tx) {
        let caps = term.capabilities();
        let supported = caps.graphics.inline.works() && !caps.passthrough_off();
        let framing = caps.framing();
        term.close().map_err(io::Error::other)?;
        if supported {
            let _ = ACTIVE.set(framing);
        }
    }
    Ok(())
}

fn id() -> ImageId {
    ImageId::new(0x800000 | (std::process::id() & 0x7fffff)).unwrap()
}

fn framed(commands: &[u8], framing: Framing) -> Vec<u8> {
    let mut out = Vec::new();
    // Each base64 chunk is a separate APC. Keep passthrough packets small.
    for apc in commands.split_inclusive(|&b| b == b'\\') {
        framing.write(&mut out, |buf| buf.extend_from_slice(apc));
    }
    out
}

pub fn finish() {
    if let Some(&framing) = ACTIVE.get() {
        let mut bytes = Vec::new();
        Delete::image(id())
            .free()
            .quiet(Quiet::Silent)
            .encode(&mut bytes);
        let _ = io::stdout().write_all(&framed(&bytes, framing));
    }
}

pub struct Image {
    pub upload: String,
    cells: Writer,
}

impl SceneCells for Image {
    fn append(&self, line: &mut String, row: usize, start: usize, end: usize) {
        let mut buf = Vec::new();
        self.cells
            .write_cells(row as u16, start as u16..end as u16, &mut buf);
        line.push_str("\x1b[0m");
        line.push_str(std::str::from_utf8(&buf).unwrap());
    }
}

pub fn image(cols: usize, rows: usize, dims: (usize, usize), samples: &[Rgb]) -> Option<Image> {
    encode(*ACTIVE.get()?, cols, rows, dims, samples)
}

fn encode(
    framing: Framing,
    cols: usize,
    rows: usize,
    (w, h): (usize, usize),
    samples: &[Rgb],
) -> Option<Image> {
    // A label can break the placeholder run at any column.
    if cols == 0
        || rows == 0
        || cols > usize::from(tgk_protocol::placeholder::MAX_DIACRITIC_VALUE) + 1
    {
        return None;
    }
    let cells = Writer::new(id(), cols as u16, rows as u16)?;
    let rgb: Vec<u8> = samples.iter().flat_map(|&(r, g, b)| [r, g, b]).collect();
    let data = miniz_oxide::deflate::compress_to_vec_zlib(&rgb, 1);
    let pixels = Pixels::rgb(w as u32, h as u32, Medium::Inline(&data)).compressed();
    let mut commands = Vec::new();
    Transmit::new(id(), pixels)
        .display(
            Placement::new()
                .cells(cols as u32, rows as u32)
                .virtual_placement(),
        )
        .quiet(Quiet::Silent)
        .encode(&mut commands);
    Some(Image {
        cells,
        upload: String::from_utf8(framed(&commands, framing)).unwrap(),
    })
}

pub fn active() -> bool {
    ACTIVE.get().is_some()
}

pub fn status(rows: &[String], dims: (usize, usize)) -> Option<&'static str> {
    if dims.0 < 48 || dims.1 < 2 || std::env::var("SYSTEMSCAPE_RENDERER").as_deref() != Ok("tgk") {
        return None;
    }
    Some(if !active() {
        " ANSI fallback | TGK inline probe unavailable"
    } else if rows
        .iter()
        .any(|r| r.contains(tgk_protocol::placeholder::PLACEHOLDER))
    {
        " TGK | 4 x 8 pixels per cell"
    } else {
        " ANSI | text view or canvas over 297 columns"
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tmux_wraps_each_chunk_and_preserves_cell_offsets() {
        let pixels: Vec<_> = (0..12800u32)
            .map(|i| {
                let [a, b, c, _] = i.wrapping_mul(0x9e3779b9).to_be_bytes();
                (a, b, c)
            })
            .collect();
        let image = encode(Framing::Tmux, 40, 10, (160, 80), &pixels).unwrap();
        let chunks = image.upload.matches("\x1bPtmux;\x1b\x1b_G").count();
        assert!(chunks > 1);
        assert_eq!(chunks, image.upload.matches("\x1b\x1b\\\x1b\\").count());
        assert!(image.upload.contains("s=160,v=80,c=40,r=10,U=1"));
        let mut line = String::new();
        image.append(&mut line, 3, 6, 10);
        assert_eq!(
            line.matches(tgk_protocol::placeholder::PLACEHOLDER).count(),
            4
        );
        assert!(line.contains(&format!(
            "{}{}",
            tgk_protocol::placeholder::diacritic(3).unwrap(),
            tgk_protocol::placeholder::diacritic(6).unwrap()
        )));
    }

    #[test]
    fn oversized_and_empty_scenes_decline_graphics() {
        for (cols, rows) in [(0, 4), (1, 0), (298, 2), (10, 298)] {
            assert!(encode(Framing::Direct, cols, rows, (0, 0), &[]).is_none());
        }
    }
}

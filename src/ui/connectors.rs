//! Project Git edits onto wrapped screen rows, then rasterize their shared
//! boundaries at image or character-cell resolution.
use super::{Color, Frame, Rect, Review, ScreenRow, palette};
use crate::config::ConnectorRenderer;
use std::{
    env,
    io::{self, Write},
    ops::Range,
};

pub(super) const WIDTH: u16 = 5;

#[derive(PartialEq)]
struct Band {
    left: Range<usize>,
    right: Range<usize>,
    removed: bool,
    added: bool,
}

#[derive(Default, PartialEq)]
struct Scene {
    // A terminal resize clears placements even if the cropped band stays put.
    screen: Rect,
    area: Rect,
    bands: Vec<Band>,
}

impl Scene {
    fn project(&mut self, area: Rect, review: &Review, rows: [&[ScreenRow]; 2]) {
        self.area = area;
        let first = rows.map(|r| r.first().map_or(0, |row| row.line));
        let last = rows.map(|r| r.last().map_or(0, |row| row.line + 1));
        let start = review
            .changes
            .partition_point(|c| c[0].end <= first[0] && c[1].end <= first[1]);
        for change in &review.changes[start..] {
            if change[0].start >= last[0] && change[1].start >= last[1] {
                break;
            }
            let [left, right] = [0, 1].map(|s| {
                let y = |line| rows[s].partition_point(|row| row.line < line);
                y(change[s].start)..y(change[s].end)
            });
            if !left.is_empty() || !right.is_empty() {
                self.bands.push(Band {
                    left,
                    right,
                    removed: !change[0].is_empty(),
                    added: !change[1].is_empty(),
                });
            }
        }
    }

    // Bands are ordered on both sides. Crop empty margins before sampling,
    // especially for a single change in a tall window.
    fn crop(&mut self) {
        let first = &self.bands[0];
        let last = self.bands.last().unwrap();
        let top = first.left.start.min(first.right.start);
        let bottom = last.left.end.max(last.right.end);
        self.area.y += top as u16;
        self.area.height = (bottom - top) as u16;
        for band in &mut self.bands {
            for range in [&mut band.left, &mut band.right] {
                range.start -= top;
                range.end -= top;
            }
        }
    }

    // Integrate vertical coverage exactly at several horizontal samples per
    // pixel. Adjacent edits share the same curve and contribute to the same
    // pixel, so neither band overwrites the other's edge.
    fn raster(&self, scale: usize, mut paint: impl FnMut(usize, usize, Color)) {
        let width = self.area.width as usize * scale;
        let height = self.area.height as usize * 2 * scale;
        let samples = if scale == 1 { 16 } else { 4 };
        let mut column = vec![[0.0f32; 2]; height];
        for x in 0..width {
            column.fill([0.0; 2]);
            for sample in 0..samples {
                let t = (x as f32 + (sample as f32 + 0.5) / samples as f32) / width as f32;
                // Cubic Bézier with horizontal tangents where the panes meet.
                let u = t * t * (3.0 - 2.0 * t);
                let edge = |a: usize, b: usize| {
                    (a as f32 + (b as f32 - a as f32) * u) * (2 * scale) as f32
                };
                for band in &self.bands {
                    let top = edge(band.left.start, band.right.start);
                    let bottom = edge(band.left.end, band.right.end);
                    let added = if !band.removed {
                        1.0
                    } else if !band.added {
                        0.0
                    } else {
                        u
                    };
                    for y in top as usize..(bottom.ceil() as usize).min(height) {
                        let coverage =
                            (bottom.min(y as f32 + 1.0) - top.max(y as f32)) / samples as f32;
                        column[y][0] += coverage * (1.0 - added);
                        column[y][1] += coverage * added;
                    }
                }
            }
            for (y, &weights) in column.iter().enumerate() {
                paint(x, y, shade(weights));
            }
        }
    }

    fn cells(&self, f: &mut Frame) {
        let background = palette().background;
        let mut top = background;
        self.raster(1, |x, y, color| {
            if y % 2 == 0 {
                top = color;
            } else if top != background || color != background {
                let cell =
                    &mut f.buffer_mut()[(self.area.x + x as u16, self.area.y + (y / 2) as u16)];
                if top == color {
                    cell.set_char('█').set_fg(top);
                } else if top == background {
                    cell.set_char('▄').set_fg(color);
                } else {
                    cell.set_char('▀').set_fg(top).set_bg(color);
                }
            }
        });
    }
}

fn shade([removed, added]: [f32; 2]) -> Color {
    let p = palette();
    if removed + added == 0.0 {
        return p.background;
    }
    let (Color::Rgb(r, g, b), Color::Rgb(r0, g0, b0), Color::Rgb(r1, g1, b1)) =
        (p.background, p.removed_text, p.inserted_text)
    else {
        // The terminal chooses the RGB values for named and indexed colors.
        return if removed + added < 0.5 {
            p.background
        } else if removed > added {
            p.removed_text
        } else {
            p.inserted_text
        };
    };
    let mix = |bg: u8, old: u8, new: u8| {
        (bg as f32 * (1.0 - removed - added) + old as f32 * removed + new as f32 * added).round()
            as u8
    };
    Color::Rgb(mix(r, r0, r1), mix(g, g0, g1), mix(b, b0, b1))
}

#[derive(Default)]
pub struct Gutter {
    graphics: bool,
    frame: Scene,
    shown: Scene,
}

impl Gutter {
    pub fn new(mode: ConnectorRenderer) -> Self {
        let graphics = match mode {
            ConnectorRenderer::Cells => false,
            ConnectorRenderer::Kitty => true,
            ConnectorRenderer::Auto => {
                let term = env::var("TERM").unwrap_or_default();
                let program = env::var("TERM_PROGRAM").unwrap_or_default();
                !["TMUX", "STY", "ZELLIJ"]
                    .iter()
                    .any(|k| env::var_os(k).is_some())
                    && !term.starts_with("screen")
                    && !term.starts_with("tmux")
                    && (matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty")
                        || matches!(program.as_str(), "kitty" | "ghostty" | "rex"))
            }
        };
        let p = palette();
        let rgb = [p.background, p.inserted_text, p.removed_text]
            .iter()
            .all(|c| matches!(c, Color::Rgb(..)));
        Self {
            graphics: graphics && rgb,
            frame: Scene::default(),
            shown: Scene::default(),
        }
    }

    pub(super) fn begin(&mut self) {
        self.frame.bands.clear();
    }

    pub(super) fn draw(
        &mut self,
        f: &mut Frame,
        area: Rect,
        review: &Review,
        rows: [&[ScreenRow]; 2],
        covered: bool,
    ) {
        self.frame.screen = f.area();
        self.frame.project(area, review, rows);
        if self.frame.bands.is_empty() {
            return;
        }
        self.frame.crop();
        // An opaque image covers these cells on graphics terminals. Captures
        // and clients that ignore Kitty escapes still get the text version.
        self.frame.cells(f);
        if !self.graphics || covered || self.frame.area.height > 256 {
            self.frame.bands.clear();
        }
    }

    // A single placement lives on the alternate screen. Only transmit when
    // the screen or the visible connector geometry changes.
    pub fn present(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.frame.bands.is_empty() {
            if !self.shown.bands.is_empty() {
                delete(out)?;
                self.shown.bands.clear();
            }
        } else if self.frame != self.shown {
            self.frame.send(out)?;
            std::mem::swap(&mut self.frame, &mut self.shown);
        }
        Ok(())
    }
}

// Scope deletion to this process's image. Never clear other terminal images.
fn image_id() -> u32 {
    std::process::id() | 0x4000_0000
}

fn delete(out: &mut impl Write) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", image_id())?;
    out.flush()
}

impl Drop for Gutter {
    fn drop(&mut self) {
        if !self.shown.bands.is_empty() && !std::thread::panicking() {
            let _ = delete(&mut io::stdout().lock());
        }
    }
}

impl Scene {
    fn send(&self, out: &mut impl Write) -> io::Result<()> {
        use flate2::{Compression, write::ZlibEncoder};
        const SCALE: usize = 16;
        let area = self.area;
        let width = area.width as usize * SCALE;
        let height = area.height as usize * 2 * SCALE;
        let mut rgb = vec![0; 3 * width * height];
        self.raster(SCALE, |x, y, color| {
            let Color::Rgb(r, g, b) = color else {
                unreachable!()
            };
            let offset = 3 * (y * width + x);
            rgb[offset..offset + 3].copy_from_slice(&[r, g, b]);
        });
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&rgb)?;
        let data = crate::clipboard::base64(&encoder.finish()?);
        // Direct Kitty transmission, quiet on every chunk. Restore the cursor
        // so ratatui's cached position still matches the terminal.
        write!(
            out,
            "\x1b7\x1b[{};{}H\x1b_Ga=T,i={},p=1,f=24,o=z,s={width},v={height},c={},r={},C=1,z=1,",
            area.y + 1,
            area.x + 1,
            image_id(),
            area.width,
            area.height
        )?;
        let mut chunks = data.as_bytes().chunks(4096).peekable();
        while let Some(chunk) = chunks.next() {
            let more = chunks.peek().is_some();
            write!(out, "q=2,m={};", u8::from(more))?;
            out.write_all(chunk)?;
            out.write_all(b"\x1b\\")?;
            if more {
                out.write_all(b"\x1b_G")?;
            }
        }
        out.write_all(b"\x1b8")?;
        out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insertion() -> Scene {
        Scene {
            screen: Rect::new(0, 0, 80, 24),
            area: Rect::new(20, 3, WIDTH, 3),
            bands: vec![Band {
                left: 0..0,
                right: 0..3,
                removed: false,
                added: true,
            }],
        }
    }

    #[test]
    fn curved_edge_has_fractional_coverage_at_both_resolutions() {
        for scale in [1, 16] {
            let mut partial = 0;
            let mut full = 0;
            let mut blank = 0;
            insertion().raster(scale, |_, _, color| {
                if color == palette().background {
                    blank += 1;
                } else if color == palette().inserted_text {
                    full += 1;
                } else {
                    partial += 1;
                }
            });
            assert!(
                partial >= WIDTH as usize,
                "edge was quantized to whole pixels"
            );
            assert_eq!(blank, full, "a symmetric wedge must cover half the area");
        }
    }

    #[test]
    fn resize_retransmits_an_identical_cropped_connector_once() -> io::Result<()> {
        use ratatui::{Terminal, backend::TestBackend};

        let review = Review::new(crate::git::Comparison {
            old: Some("before\n".into()),
            new: Some("after\n".into()),
            patch: "@@ -1 +1 @@\n-before\n+after\n".into(),
        });
        let rows = review
            .docs
            .each_ref()
            .map(|doc| doc.screen_rows(40, 10, 0).0);
        let mut terminal = Terminal::new(TestBackend::new(100, 30))?;
        let mut gutter = Gutter::new(ConnectorRenderer::Kitty);
        let mut draw = |width, height| -> io::Result<Vec<u8>> {
            terminal.backend_mut().resize(width, height);
            terminal.draw(|f| {
                gutter.begin();
                let area = Rect::new(48, 3, WIDTH, f.area().height - 4);
                gutter.draw(f, area, &review, [&rows[0], &rows[1]], false);
            })?;
            let mut out = Vec::new();
            gutter.present(&mut out)?;
            Ok(out)
        };
        let image = draw(100, 30)?;
        assert!(image.starts_with(b"\x1b7\x1b[4;49H\x1b_Ga=T,"));
        assert_eq!(draw(100, 40)?, image);
        assert!(draw(100, 40)?.is_empty());
        assert_eq!(draw(101, 40)?, image);
        assert!(draw(101, 40)?.is_empty());
        gutter.begin();
        gutter.present(&mut io::sink())
    }

    #[test]
    fn graphics_move_with_the_pane_and_clear_when_hidden() -> io::Result<()> {
        let mut gutter = Gutter::new(ConnectorRenderer::Kitty);
        let mut out = Vec::new();
        gutter.frame = insertion();
        gutter.present(&mut out)?;
        assert!(out.starts_with(b"\x1b7\x1b[4;21H\x1b_Ga=T,"));
        assert!(out.ends_with(b"\x1b\\\x1b8"));
        out.clear();
        gutter.frame = insertion();
        gutter.present(&mut out)?;
        assert!(out.is_empty());
        gutter.frame.area.x += 5;
        gutter.present(&mut out)?;
        assert!(out.starts_with(b"\x1b7\x1b[4;26H"));
        out.clear();
        gutter.begin();
        gutter.present(&mut out)?;
        assert_eq!(
            out,
            format!("\x1b_Ga=d,d=I,i={},q=2\x1b\\", image_id()).as_bytes()
        );
        Ok(())
    }
}

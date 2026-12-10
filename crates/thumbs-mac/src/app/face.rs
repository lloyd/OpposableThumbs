//! The design's type, set the way a browser sets it on a Mac: SF at the
//! right weight, optical size and tracking, Fraunces for the wordmark and
//! headlines, Menlo for code.  Text sits in CSS line boxes, so a measure
//! read off the design is the measure drawn.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, FontFamily, FontId, Galley, Pos2, Rect, Stroke,
    epaint::text::VariationCoords,
    text::{LayoutJob, TextFormat, TextWrapping},
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Sans,
    Mono,
    Serif,
}

/// One way of setting text: a family, a size in points, a weight, and any
/// letter spacing the design adds, in ems.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Face {
    kind: Kind,
    size: f32,
    weight: f32,
    spacing: f32,
    underline: bool,
    tabular: bool,
}

/// Which side of a line's anchor its text runs from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Side {
    Left,
    Center,
    Right,
}

pub(crate) const fn sans(size: f32, weight: f32) -> Face {
    Face::of(Kind::Sans, size, weight)
}

pub(crate) const fn mono(size: f32) -> Face {
    Face::of(Kind::Mono, size, 400.0)
}

pub(crate) const fn serif(size: f32, weight: f32) -> Face {
    Face::of(Kind::Serif, size, weight)
}

/// SF's own tracking (its `trak` table), in 2048ths of an em by point
/// size.  macOS applies it to system text; egui's shaper doesn't.
const TRACK: [(f32, f32); 18] = [
    (6.0, 82.0),
    (9.0, 38.0),
    (10.0, 24.0),
    (11.0, 12.0),
    (12.0, 0.0),
    (13.0, -12.0),
    (14.0, -22.0),
    (15.0, -32.0),
    (16.0, -40.0),
    (17.0, -52.0),
    (20.0, -46.0),
    (22.0, -24.0),
    (24.0, 6.0),
    (28.0, 28.0),
    (32.0, 26.0),
    (36.0, 21.0),
    (50.0, 14.0),
    (80.0, 0.0),
];

fn track(size: f32) -> f32 {
    let after = TRACK.iter().position(|(s, _)| *s >= size);
    let units = match after {
        None => 0.0,
        Some(0) => TRACK[0].1,
        Some(i) => {
            let ((a, x), (b, y)) = (TRACK[i - 1], TRACK[i]);
            x + (y - x) * (size - a) / (b - a)
        }
    };
    units / 2048.0
}

impl Face {
    const fn of(kind: Kind, size: f32, weight: f32) -> Face {
        Face {
            kind,
            size,
            weight,
            spacing: 0.0,
            underline: false,
            tabular: false,
        }
    }

    /// CSS `letter-spacing`, in ems.
    pub(crate) const fn spaced(mut self, em: f32) -> Face {
        self.spacing = em;
        self
    }

    pub(crate) const fn underlined(mut self) -> Face {
        self.underline = true;
        self
    }

    /// Digits all one width (CSS `tabular-nums`).
    pub(crate) const fn tabular(mut self) -> Face {
        self.tabular = true;
        self
    }

    /// The room SF's tabular digits each take, in 2048ths of an em.
    fn digit(&self) -> f32 {
        1290.0 + (self.weight - 400.0) * 0.285 - 51.0 * ((self.size - 17.0) / 11.0).clamp(0.0, 1.0)
    }

    /// `text` as one run, or with each digit a run of its own, spaced out
    /// to the tabular width: egui's shaper takes no font features.
    fn job(&self, p: &egui::Painter, text: &str, format: TextFormat) -> LayoutJob {
        if !self.tabular || self.kind != Kind::Sans {
            return LayoutJob::single_section(text.to_string(), format);
        }
        let room = self.digit() / 2048.0 * self.size;
        let plain = Face {
            tabular: false,
            spacing: -track(self.size),
            ..*self
        };
        // Half a digit's slack goes before it: on the run it follows, or
        // ahead of the line.
        let slack = |c: char| match c.is_ascii_digit() {
            true => (room - plain.width(p, c.encode_utf8(&mut [0; 4]))) / 2.0,
            false => 0.0,
        };
        let mut job = LayoutJob::default();
        let mut chars = text.chars().peekable();
        let mut lead = chars.peek().map_or(0.0, |c| slack(*c));
        let mut run = String::new();
        while let Some(c) = chars.next() {
            let next = chars.peek().copied();
            let after = slack(c) + next.map_or(0.0, slack);
            let mut own = format.clone();
            own.extra_letter_spacing += after;
            let digit = |c: char| c.is_ascii_digit();
            let alone = digit(c) || next.is_some_and(digit);
            if alone && !run.is_empty() {
                job.append(
                    &std::mem::take(&mut run),
                    std::mem::take(&mut lead),
                    format.clone(),
                );
            }
            run.push(c);
            if alone || next.is_none() {
                let own = if alone { own } else { format.clone() };
                job.append(&std::mem::take(&mut run), std::mem::take(&mut lead), own);
            }
        }
        job
    }

    pub(crate) fn format(&self, color: Color32) -> TextFormat {
        let (family, coords, tracked) = match self.kind {
            Kind::Sans => (
                FontFamily::Proportional,
                VariationCoords::new([
                    (b"wght", self.weight),
                    (b"opsz", self.size.clamp(17.0, 28.0)),
                ]),
                track(self.size),
            ),
            Kind::Mono => (FontFamily::Monospace, VariationCoords::default(), 0.0),
            Kind::Serif => (
                FontFamily::Name("serif".into()),
                VariationCoords::new([
                    (b"wght", self.weight),
                    (b"opsz", self.size),
                    (b"SOFT", 0.0),
                    (b"WONK", 0.0),
                ]),
                0.0,
            ),
        };
        TextFormat {
            font_id: FontId::new(self.size, family),
            coords,
            extra_letter_spacing: self.size * (tracked + self.spacing),
            color,
            ..Default::default()
        }
    }

    /// Ascent and descent in whole points, as a browser rounds them.
    fn extents(&self) -> (f32, f32) {
        let (a, d) = match self.kind {
            Kind::Sans => (1980.0 / 2048.0, 432.0 / 2048.0),
            Kind::Mono => (1901.0 / 2048.0, 483.0 / 2048.0),
            Kind::Serif => (0.978, 0.255),
        };
        ((a * self.size).round(), (d * self.size).round())
    }

    /// `text` wrapped to `width` in rows `height` tall, at most `rows` of
    /// them, the last one cut with an ellipsis.
    pub(crate) fn wrap(
        &self,
        p: &egui::Painter,
        text: &str,
        color: Color32,
        width: f32,
        height: f32,
        rows: usize,
    ) -> Arc<Galley> {
        let mut format = self.format(color);
        // Fonts load a frame late, and a test may load none.
        let bound = |f: &FontFamily| p.fonts(|fonts| fonts.definitions().families.contains_key(f));
        if !bound(&format.font_id.family) {
            format.font_id.family = FontFamily::Proportional;
        }
        format.line_height = Some(height);
        let mut job = self.job(p, text, format);
        job.wrap = TextWrapping {
            max_width: width,
            max_rows: rows,
            break_anywhere: rows == 1,
            ..Default::default()
        };
        p.layout_job(job)
    }

    pub(crate) fn width(&self, p: &egui::Painter, text: &str) -> f32 {
        self.wrap(p, text, Color32::BLACK, f32::INFINITY, self.size, 1)
            .size()
            .x
    }

    /// Paints laid-out text whose first line box starts at `top`, and
    /// returns the box it fills.
    pub(crate) fn place(
        &self,
        p: &egui::Painter,
        galley: Arc<Galley>,
        at: Pos2,
        side: Side,
        height: f32,
        color: Color32,
    ) -> Rect {
        let size = galley.size();
        let x = match side {
            Side::Left => at.x,
            // CSS spaces out the last letter too.
            Side::Center => at.x - (size.x + self.spacing * self.size) / 2.0,
            Side::Right => at.x - size.x,
        };
        let (ascent, descent) = self.extents();
        // At these sizes a browser rounds SF half a point higher.
        let nudge = match self.kind {
            Kind::Sans if self.size == 11.0 || self.size == 14.0 || self.size == 15.0 => 0.5,
            _ => 0.0,
        };
        let base = at.y + (height - ascent - descent) / 2.0 + ascent - nudge;
        let row = galley.rows.first();
        let drawn = row.map_or(0.0, |r| {
            r.pos.y + r.glyphs.first().map_or(ascent, |g| g.pos.y)
        });
        let rows = galley.rows.len().max(1) as f32;
        p.galley(egui::pos2(x, base - drawn), galley, color);
        if self.underline {
            let y = base + 1.5;
            p.rect_filled(
                Rect::from_min_size(egui::pos2(x, y - 0.5), egui::vec2(size.x, 1.0)),
                0.0,
                color,
            );
        }
        Rect::from_min_size(egui::pos2(x, at.y), egui::vec2(size.x, height * rows))
    }

    /// One line of text in a line box `height` tall.
    pub(crate) fn line(
        &self,
        p: &egui::Painter,
        text: &str,
        at: Pos2,
        side: Side,
        height: f32,
        color: Color32,
    ) -> Rect {
        self.fit(p, text, at, side, height, color, f32::INFINITY)
    }

    /// One line, cut with an ellipsis at `width`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fit(
        &self,
        p: &egui::Painter,
        text: &str,
        at: Pos2,
        side: Side,
        height: f32,
        color: Color32,
        width: f32,
    ) -> Rect {
        let galley = self.wrap(p, text, color, width, height, 1);
        self.place(p, galley, at, side, height, color)
    }
}

/// A CSS `box-shadow` falling `down`, with its blur and spread (which may
/// be negative): a Gaussian half as deep as the blur, as browsers draw it.
/// egui's own shadows fall off in a straight line.
pub(crate) fn shadow(
    ui: &egui::Ui,
    rect: Rect,
    radius: f32,
    (down, blur, spread): (f32, f32, f32),
    color: Color32,
) {
    let rect = rect.translate(egui::vec2(0.0, down)).expand(spread);
    let radius = (radius + spread).max(0.0).min(rect.height() / 2.0);
    let out = rect.expand(blur * 1.5);
    // Drawn small: it's a blur.
    let scale = (4.0 / blur).min(2.0);
    let dims = [
        (out.width() * scale).ceil() as usize,
        (out.height() * scale).ceil() as usize,
    ];
    if rect.width() <= 0.0 || rect.height() <= 0.0 || dims[0] > 4096 || dims[1] > 4096 {
        return;
    }
    // One texture a shadow, drawn again only when its box changes size.
    let id = egui::Id::new(("shadow", down as i32, blur as i32, spread as i32));
    let key = (dims, (radius * 8.0) as i32, color);
    type Kept = (([usize; 2], i32, Color32), egui::TextureHandle);
    let have: Option<Kept> = ui.ctx().data(|d| d.get_temp(id));
    let texture = match have {
        Some((k, t)) if k == key => t,
        _ => {
            let image = blurred(dims, scale, rect.size(), radius, blur / 2.0, color);
            let t = ui
                .ctx()
                .load_texture("shadow", image, egui::TextureOptions::LINEAR);
            ui.ctx().data_mut(|d| d.insert_temp(id, (key, t.clone())));
            t
        }
    };
    let uv = Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0));
    let size = egui::vec2(dims[0] as f32, dims[1] as f32) / scale;
    let to = Rect::from_min_size(out.min, size);
    ui.painter().image(texture.id(), to, uv, Color32::WHITE);
}

/// A rounded box blurred by a Gaussian of deviation `sigma`, three of them
/// clear of the image's edges.
fn blurred(
    dims: [usize; 2],
    scale: f32,
    size: egui::Vec2,
    radius: f32,
    sigma: f32,
    color: Color32,
) -> egui::ColorImage {
    // The share of a Gaussian below x (a logistic is within 0.01 of it).
    let below = |x: f32| 1.0 / (1.0 + (-1.702 * x / sigma).exp());
    let (w, h) = (size.x, size.y);
    let steps = ((h / sigma * 6.0).ceil() as usize).max(16);
    // The box as thin rows: each one's middle, its inset, and its share.
    let edge = |i: usize| h * i as f32 / steps as f32;
    let rows: Vec<(f32, f32, f32)> = (0..steps)
        .map(|i| {
            let y = (edge(i) + edge(i + 1)) / 2.0;
            let off = (radius - y.min(h - y)).max(0.0);
            (
                edge(i),
                edge(i + 1),
                radius - (radius * radius - off * off).sqrt(),
            )
        })
        .collect();
    let mut image = egui::ColorImage::filled(dims, Color32::TRANSPARENT);
    let at = |i: usize| (i as f32 + 0.5) / scale - 3.0 * sigma;
    for py in 0..dims[1] {
        let y = at(py);
        let weights: Vec<(f32, f32)> = rows
            .iter()
            .map(|(a, b, inset)| (below(b - y) - below(a - y), *inset))
            .collect();
        for px in 0..dims[0] {
            let x = at(px);
            let cover: f32 = weights
                .iter()
                .map(|(k, inset)| k * (below(w - inset - x) - below(inset - x)))
                .sum();
            image.pixels[py * dims[0] + px] = color.gamma_multiply(cover.clamp(0.0, 1.0));
        }
    }
    image
}

/// A filled box with a one point border inside it.
pub(crate) fn boxed(p: &egui::Painter, rect: Rect, radius: f32, fill: Color32, line: Color32) {
    p.rect(
        rect,
        egui::CornerRadius::same(radius as u8),
        fill,
        Stroke::new(1.0, line),
        egui::StrokeKind::Inside,
    );
}

/// A line icon from the design, as SVG on a 24 point grid, drawn sharp at
/// the screen's own resolution.
pub(crate) fn art(ui: &egui::Ui, rect: Rect, svg: &'static str, color: Color32) {
    let px = (rect.width() * ui.ctx().pixels_per_point())
        .round()
        .max(1.0) as u32;
    let id = egui::Id::new(("art", svg, color, px));
    let have: Option<egui::TextureHandle> = ui.ctx().data(|d| d.get_temp(id));
    let texture = match have {
        Some(t) => t,
        None => {
            let Some(image) = draw(svg, color, px) else {
                return;
            };
            let t = ui
                .ctx()
                .load_texture("art", image, egui::TextureOptions::LINEAR);
            ui.ctx().data_mut(|d| d.insert_temp(id, t.clone()));
            t
        }
    };
    let uv = Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0));
    ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
}

/// A site's icon as pixels, at most 64 a side: PNG, ICO or SVG.
pub(crate) fn site_image(icon: &crate::state::Icon) -> Option<egui::ColorImage> {
    use resvg::{tiny_skia, usvg};
    if icon.mime.contains("svg") {
        let tree = usvg::Tree::from_data(
            &icon.bytes,
            &usvg::Options::default(),
            &usvg::Resolvers::default(),
        )
        .ok()?;
        let mut pix = tiny_skia::Pixmap::new(64, 64)?;
        let s = 64.0 / tree.size().width().max(tree.size().height());
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(s, s),
            &mut pix.as_mut(),
        );
        return Some(egui::ColorImage::from_rgba_premultiplied(
            [64, 64],
            pix.data(),
        ));
    }
    let mut img = image::load_from_memory(&icon.bytes).ok()?.to_rgba8();
    if img.width() > 64 || img.height() > 64 {
        img = image::imageops::thumbnail(&img, 64, 64);
    }
    let size = [img.width() as usize, img.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()))
}

/// A site's mark in `rect`: its icon when there is one, else its first
/// letter on a tile, so every site reads at a glance either way.
pub(crate) fn site_mark(ui: &egui::Ui, rect: Rect, site: &str, icon: Option<&crate::state::Icon>) {
    let texture = icon.and_then(|i| {
        let id = egui::Id::new(("site-icon", site, i.bytes.len()));
        if let Some(t) = ui
            .ctx()
            .data(|d| d.get_temp::<Option<egui::TextureHandle>>(id))
        {
            return t;
        }
        let t = site_image(i).map(|img| {
            ui.ctx()
                .load_texture(format!("site-{site}"), img, egui::TextureOptions::LINEAR)
        });
        ui.ctx().data_mut(|d| d.insert_temp(id, t.clone()));
        t
    });
    let p = ui.painter();
    match texture {
        Some(t) => {
            let uv = Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0));
            p.image(t.id(), rect, uv, Color32::WHITE);
        }
        None => {
            let letter: String = site
                .chars()
                .find(|c| c.is_alphanumeric())
                .map(|c| c.to_uppercase().collect())
                .unwrap_or_default();
            p.rect_filled(
                rect,
                egui::CornerRadius::same(4),
                Color32::from_rgb(0xE4, 0xDF, 0xD3),
            );
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                letter,
                egui::FontId::proportional(rect.height() * 0.62),
                Color32::from_rgb(0x5C, 0x63, 0x5A),
            );
        }
    }
}

fn draw(svg: &str, color: Color32, px: u32) -> Option<egui::ColorImage> {
    use resvg::{tiny_skia, usvg};
    let hex = format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b());
    let whole = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\">{}</svg>",
        svg.replace("currentColor", &hex)
    );
    let tree = usvg::Tree::from_str(
        &whole,
        &usvg::Options::default(),
        &usvg::Resolvers::default(),
    )
    .ok()?;
    let mut image = tiny_skia::Pixmap::new(px, px)?;
    let scale = px as f32 / tree.size().width();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut image.as_mut(),
    );
    let side = px as usize;
    Some(egui::ColorImage::from_rgba_premultiplied(
        [side, side],
        image.data(),
    ))
}

pub(crate) const MARK: &str = r##"<rect width="24" height="24" rx="7" fill="#2E3830"/><path d="M15.5 5.5a3.6 3.6 0 0 0-3.3 4.9l-5.4 5.4 1.9 1.9 5.4-5.4a3.6 3.6 0 0 0 4.9-3.3l-2.1 2.1-1.9-.6-.6-1.9z" fill="#F28B54"/>"##;
pub(crate) const ASK: &str = r#"<path d="M4 5h16v11H9l-5 4z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#;
pub(crate) const WRENCH: &str = r#"<path d="M14.7 6.3a4 4 0 0 0-5 5L4 17l3 3 5.7-5.7a4 4 0 0 0 5-5l-2.4 2.4-2.6-.4-.4-2.6z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#;
pub(crate) const LINES: &str = r#"<path d="M4 6h10M4 12h16M4 18h7" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#;
pub(crate) const TICK: &str = r#"<path d="M5 12.5l4.5 4.5L19 7.5" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"/>"#;
pub(crate) const KEY: &str = r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="8" cy="15" r="4"/><path d="M11 12l8-8M16 7l3 3M14 9l2 2"/></g>"#;
pub(crate) const LOCK: &str = r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/></g>"#;
pub(crate) const OUT: &str = r#"<path d="M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>"#;
pub(crate) const CHECK: &str = r#"<path d="M5 12.5l4.5 4.5L19 7.5" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/>"#;
pub(crate) const NEW: &str = r#"<g fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M11 4H6a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-5"/><path d="M17.5 3.5a2.1 2.1 0 0 1 3 3L12 15l-4 1 1-4z"/></g>"#;
pub(crate) const UP: &str = r#"<path d="M12 19V5M6 11l6-6 6 6" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_follows_the_fonts_own_table() {
        assert_eq!(track(12.0), 0.0);
        assert_eq!(track(13.0), -12.0 / 2048.0);
        // Between two sizes it runs straight from one to the other.
        assert_eq!(track(18.0), -50.0 / 2048.0);
        assert_eq!(track(200.0), 0.0);
    }

    #[test]
    fn every_icon_draws() {
        for svg in [MARK, ASK, WRENCH, LINES, TICK, UP, NEW] {
            let image = draw(svg, Color32::WHITE, 32).expect(svg);
            assert!(image.pixels.iter().any(|p| p.a() > 0), "{svg}");
        }
    }
}

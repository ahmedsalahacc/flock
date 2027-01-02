//! Text: the built-in font, and a texture with the characters drawn so far.
//!
//! The font is Inter SemiBold with Latin, Greek and Cyrillic letters and some
//! symbols (`Inter-LICENSE.txt`). Other characters are drawn as a box.

use std::collections::HashMap;
use std::sync::OnceLock;

use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont};

/// Larger characters are drawn this large and stretched.
const MAX_PX: f32 = 256.0;
/// A tab is this many spaces.
const TAB: f32 = 4.0;

fn font() -> &'static FontRef<'static> {
    static FONT: OnceLock<FontRef<'static>> = OnceLock::new();
    FONT.get_or_init(|| {
        FontRef::try_from_slice(include_bytes!("Inter-SemiBold.otf")).expect("the built-in font")
    })
}

/// Calls `each` with every character that can be seen, and where it starts on
/// its line's baseline. Gives the width and height of the text.
pub fn layout(text: &str, size: f32, mut each: impl FnMut(GlyphId, [f32; 2])) -> [f32; 2] {
    let font = font().as_scaled(PxScale::from(size));
    let (mut x, mut width, mut lines) = (0.0f32, 0.0f32, 0.0f32);
    for c in text.chars() {
        match c {
            '\n' => {
                lines += 1.0;
                x = 0.0;
            }
            '\t' => x += TAB * font.h_advance(font.glyph_id(' ')),
            c if c.is_control() => {}
            c => {
                let id = font.glyph_id(c);
                each(id, [x, lines * size + font.ascent()]);
                x += font.h_advance(id);
            }
        }
        width = width.max(x);
    }
    [width, (lines + 1.0) * size]
}

/// Width and height of `text` with lines `size` high.
pub fn text_size(text: &str, size: f64) -> Result<[f64; 2], String> {
    if !size.is_finite() {
        return Err(format!("text can't be {size} high"));
    }
    Ok(layout(text, size.max(0.0) as f32, |_, _| {}).map(f64::from))
}

/// Where a character is in the texture, and where to draw it from the point
/// on the baseline: both in pixels.
#[derive(Clone, Copy)]
pub struct Place {
    pub at: [u32; 2],
    pub size: [u32; 2],
    pub offset: [f32; 2],
    /// How much larger to draw it.
    pub stretch: f32,
}

/// The texture is full: start the frame again with a larger or empty one.
#[derive(Debug)]
pub struct Full;

/// The characters drawn so far, each once for each size in pixels. One byte
/// for each pixel: how much of it is covered.
pub struct Atlas {
    pub side: u32,
    pub pixels: Vec<u8>,
    /// Has it changed since it was copied to the GPU?
    pub changed: bool,
    max_side: u32,
    /// `None`: nothing to see, like a space.
    places: HashMap<(GlyphId, u32), Option<Place>>,
    /// The row being filled: where the next one goes, and how high it is.
    next: [u32; 2],
    row: u32,
}

impl Atlas {
    pub fn new(side: u32, max_side: u32) -> Atlas {
        Atlas {
            side,
            pixels: vec![0; (side * side) as usize],
            changed: true,
            max_side: max_side.max(side),
            places: HashMap::new(),
            next: [1, 1],
            row: 0,
        }
    }

    /// Empty, and larger if it can be.
    pub fn grow(&mut self) {
        *self = Atlas::new((self.side * 2).min(self.max_side), self.max_side);
    }

    /// Can it get larger?
    pub fn can_grow(&self) -> bool {
        self.side < self.max_side
    }

    /// The character for lines `px` pixels high.
    pub fn place(&mut self, id: GlyphId, px: f32) -> Result<Option<Place>, Full> {
        let drawn = px.clamp(1.0, MAX_PX).round();
        let stretch = match px > MAX_PX {
            true => px / drawn,
            false => 1.0,
        };
        let found = match self.places.get(&(id, drawn as u32)) {
            Some(place) => *place,
            None => {
                let place = self.draw(id, drawn)?;
                self.places.insert((id, drawn as u32), place);
                place
            }
        };
        Ok(found.map(|p| Place { stretch, ..p }))
    }

    fn draw(&mut self, id: GlyphId, px: f32) -> Result<Option<Place>, Full> {
        let Some(outline) = font().outline_glyph(id.with_scale(PxScale::from(px))) else {
            return Ok(None);
        };
        let bounds = outline.px_bounds();
        let size = [bounds.width().ceil() as u32, bounds.height().ceil() as u32];
        // An empty pixel around each, so none shows at another's edge.
        if self.next[0] + size[0] + 1 > self.side {
            self.next = [1, self.next[1] + self.row + 1];
            self.row = 0;
        }
        if self.next[0] + size[0] + 1 > self.side || self.next[1] + size[1] + 1 > self.side {
            return Err(Full);
        }
        let at = self.next;
        outline.draw(|x, y, covered| {
            if x < size[0] && y < size[1] {
                let i = (at[1] + y) * self.side + at[0] + x;
                self.pixels[i as usize] = (covered.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        });
        self.next[0] += size[0] + 1;
        self.row = self.row.max(size[1]);
        self.changed = true;
        Ok(Some(Place {
            at,
            size,
            offset: [bounds.min.x, bounds.min.y],
            stretch: 1.0,
        }))
    }
}

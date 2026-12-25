//! The text of PDF files, for a model to read.
//!
//! A PDF says where to paint characters, not what the words and lines are. So those are worked out
//! from the places. A page that is only a picture, such as a scan, is given as that picture.

use crate::glyphs;
use crate::shown::{Picture, ShownFile};
use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, LoadOptions, Object, ObjectId, Stream};
use std::collections::{BTreeMap, HashMap};
use unicode_normalization::UnicodeNormalization;

/// The largest file that is read.
pub const MAX_FILE: usize = 32 * 1024 * 1024;
// A small file can ask for endless work, so there is a limit to each kind of it.
const MAX_UNPACKED: usize = 64 * 1024 * 1024;
const MAX_UNPACKED_IN_ALL: usize = 512 * 1024 * 1024;
const MAX_STEPS: usize = 10_000_000;
const MAX_TEXT: usize = 16 * 1024 * 1024;
const MAX_FORMS: usize = 8;
const MAX_STATES: usize = 256;

/// The narrowest gap between two characters that is a space, in parts of the font size.
const SPACE: f64 = 0.15;
/// A gap this wide is between two columns of a table.
const COLUMN: f64 = 2.0;
/// Space that is added to each character and is more than a design does to spread a title.
const WIDE: f64 = 0.3;

/// Whether the content of a file is a PDF.
pub fn is_pdf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

/// The text of each page, below a line such as `# Page 1 of 3`.
pub fn read(bytes: &[u8]) -> Result<ShownFile, String> {
    let left = Left {
        steps: MAX_STEPS,
        unpacked: MAX_UNPACKED_IN_ALL,
    };
    read_with(bytes, left)
}

fn read_with(bytes: &[u8], mut left: Left) -> Result<ShownFile, String> {
    if bytes.len() > MAX_FILE {
        return Err(format!("it is larger than {} MB", MAX_FILE >> 20));
    }
    let options = LoadOptions::with_max_decompressed_size(MAX_UNPACKED);
    let doc = Document::load_mem_with_options(bytes, options).map_err(|e| match e {
        lopdf::Error::InvalidPassword | lopdf::Error::Decryption(_) => {
            "it is protected with a password".to_string()
        }
        e => e.to_string(),
    })?;
    let pages: Vec<ObjectId> = doc.page_iter().collect();
    if pages.is_empty() {
        return Err("it has no pages, or it is damaged".into());
    }
    let mut shown = ShownFile::default();
    let mut page = Page::new(&doc, &mut left);
    for (id, n) in pages.iter().zip(1..) {
        shown
            .text
            .push_str(&format!("# Page {n} of {}\n", pages.len()));
        page.start();
        page.read(*id);
        let (text, unknown) = (std::mem::take(&mut page.out), page.unknown);
        let picture = page.picture;
        let is_known = |c: &char| !c.is_whitespace() && *c != char::REPLACEMENT_CHARACTER;
        let known = text.chars().filter(is_known).count();
        if unknown > known {
            shown.text.push_str(
                "[the text of this page can't be read: its fonts don't say which characters they show]\n",
            );
        } else if known > 0 {
            for line in text.trim_matches('\n').lines() {
                shown.text.push_str(line.trim_end());
                shown.text.push('\n');
            }
        } else if let Some(jpeg) = picture.and_then(jpeg) {
            let line = shown.text.lines().count() + 1;
            let data = base64(jpeg);
            shown.pictures.push(Picture { line, data });
            shown.text.push_str(&format!(
                "[this page is a picture: to see it, read only line {line}, with start_line {line} and end_line {line}]\n"
            ));
        } else if picture.is_some() {
            shown
                .text
                .push_str("[this page is a picture without text]\n");
        } else {
            shown.text.push_str("[no text]\n");
        }
        shown.text.push('\n');
        if page.left.steps == 0 || page.left.unpacked == 0 || shown.text.len() > MAX_TEXT {
            shown
                .text
                .push_str("[the file is too complex to read any further]\n");
            break;
        }
    }
    Ok(shown)
}

/// What may still be done for this file.
struct Left {
    steps: usize,
    unpacked: usize,
}

impl Left {
    fn unpack(&mut self, stream: &Stream) -> Option<Vec<u8>> {
        let limit = self.unpacked.min(MAX_UNPACKED);
        let content = stream.get_plain_content_with_limit(limit);
        // One that is too large has cost as much as was allowed.
        let used = content.as_ref().map_or(limit / 8, Vec::len);
        self.unpacked = self.unpacked.saturating_sub(used.max(1_000));
        content.ok()
    }
}

/// `[a b c d e f]`, as PDF writes it.
#[derive(Clone, Copy)]
struct Matrix([f64; 6]);

impl Matrix {
    const ONE: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    fn then(self, next: Self) -> Self {
        let ([a, b, c, d, e, f], n) = (self.0, next.0);
        Self([
            a * n[0] + b * n[2],
            a * n[1] + b * n[3],
            c * n[0] + d * n[2],
            c * n[1] + d * n[3],
            e * n[0] + f * n[2] + n[4],
            e * n[1] + f * n[3] + n[5],
        ])
    }

    fn moved(self, x: f64, y: f64) -> Self {
        Self([1.0, 0.0, 0.0, 1.0, x, y]).then(self)
    }

    fn of(values: &[Object]) -> Option<Self> {
        let values: Vec<f64> = values.iter().filter_map(number).collect();
        values.try_into().ok().map(Self)
    }
}

fn number(value: &Object) -> Option<f64> {
    value.as_float().ok().map(f64::from)
}

/// What says which characters the codes of a font stand for.
enum Codes {
    /// The characters of each of the 256 codes. `None` for one without a known meaning.
    One(Vec<Option<String>>),
    /// The characters of codes that have two bytes.
    Table(HashMap<u32, String>),
    /// The codes are characters themselves, in UTF-16.
    Utf16,
    Unknown,
}

struct Font {
    codes: Codes,
    has_two_bytes: bool,
    widths: HashMap<u32, f64>,
    other_width: f64,
}

impl Font {
    fn new(doc: &Document, font: &Dictionary, left: &mut Left) -> Self {
        let name = |key: &[u8]| font.get_deref(key, doc).and_then(Object::as_name).ok();
        let has_two_bytes = name(b"Subtype") == Some(b"Type0");
        let table = font
            .get_deref(b"ToUnicode", doc)
            .and_then(Object::as_stream);
        let table = table.ok().and_then(|table| left.unpack(table));
        let table = table.map(|table| unicode_table(&table, &mut left.steps));
        let table = table.filter(|table| !table.is_empty());
        let codes = match (has_two_bytes, table) {
            (false, table) => {
                Self::characters(doc, font, table, left).map_or(Codes::Unknown, Codes::One)
            }
            (true, Some(table)) => Codes::Table(table),
            (true, None) => match name(b"Encoding").map(String::from_utf8_lossy) {
                Some(name) if name.contains("UTF16") || name.contains("UCS2") => Codes::Utf16,
                _ => Codes::Unknown,
            },
        };
        let mut new = Self {
            codes,
            has_two_bytes,
            widths: HashMap::new(),
            other_width: 0.0,
        };
        match has_two_bytes {
            true => new.read_glyph_widths(doc, font, &mut left.steps),
            false => new.read_widths(doc, font, name(b"BaseFont").unwrap_or_default()),
        }
        new
    }

    /// The characters of a font whose codes have one byte. `None` if nothing says what they are.
    fn characters(
        doc: &Document,
        font: &Dictionary,
        table: Option<HashMap<u32, String>>,
        left: &mut Left,
    ) -> Option<Vec<Option<String>>> {
        let descriptor = font.get_deref(b"FontDescriptor", doc);
        let descriptor = descriptor.and_then(Object::as_dict).ok();
        let encoding = font.get_deref(b"Encoding", doc).ok();
        let named = |encoding: Option<&Object>| {
            let name = encoding.and_then(|name| name.as_name().ok());
            glyphs::encoding(name.unwrap_or_default())
        };
        let mut known = match encoding {
            Some(Object::Dictionary(encoding)) => named(encoding.get(b"BaseEncoding").ok()),
            Some(encoding) => named(Some(encoding)),
            None if table.is_some() => vec![None; 256],
            // Its codes are the numbers of glyphs, in an order of its own.
            None if descriptor.is_some_and(|d| d.has(b"FontFile2")) => return None,
            None => named(None),
        };
        // A font of type 1 can have its own encoding, in lines such as `dup 12 /fi put`.
        let file = descriptor.and_then(|d| d.get_deref(b"FontFile", doc).ok());
        if let (None, Some(file)) = (encoding, file.and_then(|file| file.as_stream().ok())) {
            let file = left.unpack(file).unwrap_or_default();
            let end = file.windows(5).position(|part| part == b"eexec");
            let head = String::from_utf8_lossy(&file[..end.unwrap_or(0)]);
            let mut words = head.split_whitespace();
            while words.any(|word| word == "dup") {
                let code = words.next().and_then(|code| code.parse::<u8>().ok());
                let name = words.next().and_then(|name| name.strip_prefix('/'));
                if let (Some(code), Some(name)) = (code, name) {
                    known[usize::from(code)] = glyphs::named(name);
                }
            }
        }
        let changes = encoding.and_then(|all| all.as_dict().ok());
        let changes = changes.and_then(|all| all.get_deref(b"Differences", doc).ok());
        let mut code = 0;
        for part in changes
            .and_then(|all| all.as_array().ok())
            .into_iter()
            .flatten()
        {
            match resolved(doc, part) {
                Object::Integer(next) => code = usize::try_from(*next).unwrap_or(256),
                Object::Name(name) => {
                    if let Some(known) = known.get_mut(code) {
                        *known = glyphs::named(&String::from_utf8_lossy(name));
                    }
                    code = code.saturating_add(1);
                }
                _ => {}
            }
        }
        for (code, text) in table.into_iter().flatten() {
            if let Some(known) = known.get_mut(code as usize) {
                *known = Some(text);
            }
        }
        Some(known)
    }

    fn read_widths(&mut self, doc: &Document, font: &Dictionary, name: &[u8]) {
        // Only fonts of type 3 have their own scale.
        let matrix = font
            .get_deref(b"FontMatrix", doc)
            .and_then(Object::as_array);
        let scale = matrix.ok().and_then(|m| Matrix::of(m));
        let scale = scale.map_or(1.0, |m| m.0[0].abs() * 1_000.0);
        let first = font.get_deref(b"FirstChar", doc).and_then(Object::as_i64);
        let first = first.ok().and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
        if let Ok(widths) = font.get_deref(b"Widths", doc).and_then(Object::as_array) {
            let widths = widths.iter().take(256).map(|w| resolved(doc, w));
            let widths = widths.map(|w| number(w).unwrap_or(0.0) * scale);
            self.widths = (first..=u32::MAX).zip(widths).collect();
            let descriptor = font.get_deref(b"FontDescriptor", doc);
            let descriptor = descriptor.and_then(Object::as_dict).ok();
            let other = descriptor.and_then(|d| d.get_deref(b"MissingWidth", doc).ok());
            self.other_width = other.and_then(number).unwrap_or(0.0);
            return;
        }
        // Fonts that every reader has need not say how wide they are.
        let has = |part: &str| String::from_utf8_lossy(name).contains(part);
        self.other_width = if has("Courier") { 600.0 } else { 500.0 };
        let known = match () {
            _ if has("Courier") => return,
            _ if has("Times") => &TIMES,
            _ => &HELVETICA,
        };
        self.widths = (32..).zip(known.iter().map(|w| f64::from(*w))).collect();
    }

    fn read_glyph_widths(&mut self, doc: &Document, font: &Dictionary, steps: &mut usize) {
        self.other_width = 1_000.0;
        let below = font
            .get_deref(b"DescendantFonts", doc)
            .and_then(Object::as_array);
        let below = below.ok().and_then(|all| all.first());
        let Some(below) = below.and_then(|font| resolved(doc, font).as_dict().ok()) else {
            return;
        };
        if let Some(width) = below.get_deref(b"DW", doc).ok().and_then(number) {
            self.other_width = width;
        }
        // It has parts such as `5 [500 600]` and `7 9 500`.
        let list = below.get_deref(b"W", doc).and_then(Object::as_array);
        let mut list = list.into_iter().flatten().map(|part| resolved(doc, part));
        while let (Some(first), Some(second)) = (list.next(), list.next()) {
            let Some(first) = number(first).map(|n| n as u32) else {
                return;
            };
            if let Ok(widths) = second.as_array() {
                *steps = steps.saturating_sub(widths.len());
                let widths = widths.iter().take(65_536);
                let widths = widths.map(|w| number(resolved(doc, w)).unwrap_or(0.0));
                self.widths.extend((first..=u32::MAX).zip(widths));
            } else if let (Some(last), Some(width)) = (number(second), list.next().and_then(number))
            {
                let last = (last as u32).min(first.saturating_add(65_535));
                *steps = steps.saturating_sub(last.saturating_sub(first) as usize + 1);
                self.widths.extend((first..=last).map(|code| (code, width)));
            }
            if self.widths.len() > 65_536 || *steps == 0 {
                return;
            }
        }
    }

    /// The codes in a string.
    fn codes(&self, bytes: &[u8]) -> impl Iterator<Item = u32> {
        let step = if self.has_two_bytes { 2 } else { 1 };
        let code = |part: &[u8]| part.iter().fold(0, |code, b| code << 8 | u32::from(*b));
        bytes.chunks(step).map(code).collect::<Vec<_>>().into_iter()
    }

    fn characters_of(&self, code: u32) -> Option<String> {
        match &self.codes {
            Codes::One(all) => all.get(code as usize).cloned().flatten(),
            Codes::Table(all) => all.get(&code).cloned(),
            Codes::Utf16 => char::from_u32(code).map(String::from),
            Codes::Unknown => None,
        }
    }

    fn width(&self, code: u32) -> f64 {
        self.widths.get(&code).copied().unwrap_or(self.other_width)
    }
}

/// The characters of each code, from the lines `<0001> <0041>` below `beginbfchar` and
/// `<0001> <0005> <0041>` below `beginbfrange`. Programs differ in what they write around these.
fn unicode_table(content: &[u8], steps: &mut usize) -> HashMap<u32, String> {
    #[derive(PartialEq)]
    enum In {
        Chars,
        Ranges,
        Other,
    }
    let code = |hex: &[u16]| {
        hex.iter()
            .fold(0u32, |code, part| code << 16 | u32::from(*part))
    };
    let text = |hex: &[u16]| {
        let text = String::from_utf16_lossy(hex);
        text.trim_matches('\0').to_string()
    };
    let mut table = HashMap::new();
    // Whether there may be more.
    let mut add = |code: u32, text: String| {
        *steps = steps.saturating_sub(1);
        if !text.is_empty() && *steps > 0 {
            table.insert(code, text);
        }
        *steps > 0
    };
    let mut place = In::Other;
    // The parts of the line so far, and where in a list in it we are.
    let mut parts: Vec<Vec<u16>> = Vec::new();
    let mut in_list = None;
    let mut rest = content;
    while let Some((first, after)) = rest.split_first() {
        rest = after;
        match first {
            b'<' if after.first() == Some(&b'<') => rest = &after[1..],
            b'<' => {
                let end = after.iter().position(|b| *b == b'>').unwrap_or(after.len());
                let digits = after[..end]
                    .iter()
                    .filter_map(|b| char::from(*b).to_digit(16));
                let digits: Vec<u16> = digits.map(|digit| digit as u16).collect();
                rest = after.get(end + 1..).unwrap_or_default();
                let hex: Vec<u16> = digits
                    .rchunks(4)
                    .rev()
                    .map(|part| part.iter().fold(0, |all, digit| all << 4 | digit))
                    .collect();
                if let (Some(nth), Some(start)) = (&mut in_list, parts.first()) {
                    add(code(start).saturating_add(*nth), text(&hex));
                    *nth += 1;
                    continue;
                }
                parts.push(hex);
                match (&place, parts.as_slice()) {
                    (In::Chars, [one, to]) => {
                        add(code(one), text(to));
                        parts.clear();
                    }
                    (In::Ranges, [start, end, to]) => {
                        let mut to = to.clone();
                        for code in code(start)..=code(end) {
                            if !add(code, text(&to)) {
                                break;
                            }
                            if let Some(last) = to.last_mut() {
                                *last = last.wrapping_add(1);
                            }
                        }
                        parts.clear();
                    }
                    (In::Other, _) => parts.clear(),
                    _ => {}
                }
            }
            b'[' if place == In::Ranges => in_list = Some(0),
            b']' => {
                in_list = None;
                parts.clear();
            }
            b'%' => {
                let end = after.iter().position(|b| matches!(b, b'\n' | b'\r'));
                rest = &after[end.unwrap_or(after.len())..];
            }
            b'b' | b'e' => {
                place = match () {
                    _ if after.starts_with(b"eginbfchar") => In::Chars,
                    _ if after.starts_with(b"eginbfrange") => In::Ranges,
                    _ if after.starts_with(b"ndbf") => In::Other,
                    _ => continue,
                };
                parts.clear();
            }
            _ => {}
        }
    }
    table
}

fn resolved<'a>(doc: &'a Document, object: &'a Object) -> &'a Object {
    doc.dereference(object).map_or(object, |(_, object)| object)
}

#[derive(Clone)]
struct State {
    place: Matrix,
    font: Option<usize>,
    size: f64,
    between_chars: f64,
    between_words: f64,
    stretch: f64,
    line_height: f64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            place: Matrix::ONE,
            font: None,
            size: 0.0,
            between_chars: 0.0,
            between_words: 0.0,
            stretch: 1.0,
            line_height: 0.0,
        }
    }
}

/// Where the last characters ended.
#[derive(Clone, Copy)]
struct End {
    x: f64,
    y: f64,
    size: f64,
}

/// Characters that were painted in one go, with their place on the line.
struct Piece {
    start: f64,
    end: f64,
    size: f64,
    text: String,
}

struct Page<'a, 'l> {
    doc: &'a Document,
    left: &'l mut Left,
    fonts: Vec<Font>,
    known_fonts: HashMap<*const Dictionary, usize>,
    state: State,
    text: Matrix,
    line: Matrix,
    end: Option<End>,
    /// The line that is being read.
    pieces: Vec<Piece>,
    out: String,
    /// How many characters could not be read.
    unknown: usize,
    /// The largest picture on the page.
    picture: Option<&'a Stream>,
}

impl<'a, 'l> Page<'a, 'l> {
    fn new(doc: &'a Document, left: &'l mut Left) -> Self {
        Self {
            doc,
            left,
            fonts: Vec::new(),
            known_fonts: HashMap::new(),
            state: State::default(),
            text: Matrix::ONE,
            line: Matrix::ONE,
            end: None,
            pieces: Vec::new(),
            out: String::new(),
            unknown: 0,
            picture: None,
        }
    }

    /// Forgets the last page, but not the fonts, which pages share.
    fn start(&mut self) {
        self.state = State::default();
        (self.text, self.line) = (Matrix::ONE, Matrix::ONE);
        (self.end, self.picture, self.unknown) = (None, None, 0);
        self.out.clear();
    }

    fn read(&mut self, id: ObjectId) {
        let mut content = Vec::new();
        for id in self.doc.get_page_contents(id) {
            if let Ok(stream) = self.doc.get_object(id).and_then(Object::as_stream) {
                content.extend(self.left.unpack(stream).unwrap_or_default());
                content.push(b'\n');
                if content.len() > MAX_UNPACKED {
                    break;
                }
            }
        }
        let mut resources = Vec::new();
        if let Ok((own, others)) = self.doc.get_page_resources(id) {
            let others = others
                .iter()
                .filter_map(|id| self.doc.get_dictionary(*id).ok());
            resources = own.into_iter().chain(others).collect();
        }
        self.run(&content, &resources, 0);
        self.finish_line();
    }

    /// Follows the steps that paint a page, or a form on it.
    fn run(&mut self, content: &[u8], resources: &[&'a Dictionary], depth: usize) {
        let mut fonts: BTreeMap<Vec<u8>, Option<usize>> = BTreeMap::new();
        let mut saved = Vec::new();
        let mut not_saved = 0;
        for step in Content::decode_iter(content) {
            let Ok(Operation { operator, operands }) = step else {
                return;
            };
            if self.left.steps == 0 || self.out.len() > MAX_TEXT {
                return;
            }
            self.left.steps -= 1;
            let value = |n: usize| operands.get(n).and_then(number);
            match operator.as_str() {
                "q" if saved.len() < MAX_STATES => saved.push(self.state.clone()),
                "q" => not_saved += 1,
                "Q" if not_saved > 0 => not_saved -= 1,
                "Q" => self.state = saved.pop().unwrap_or(self.state.clone()),
                "cm" => {
                    if let Some(matrix) = Matrix::of(&operands) {
                        self.state.place = matrix.then(self.state.place);
                    }
                }
                "BT" => (self.text, self.line) = (Matrix::ONE, Matrix::ONE),
                "Tf" => {
                    let name = operands.first().and_then(|name| name.as_name().ok());
                    let name = name.unwrap_or_default();
                    if !fonts.contains_key(name) {
                        fonts.insert(name.to_vec(), self.font(name, resources));
                    }
                    self.state.font = fonts[name];
                    self.state.size = value(1).unwrap_or(0.0);
                }
                "Tc" => self.state.between_chars = value(0).unwrap_or(0.0),
                "Tw" => self.state.between_words = value(0).unwrap_or(0.0),
                "Tz" => self.state.stretch = value(0).unwrap_or(100.0) / 100.0,
                "TL" => self.state.line_height = value(0).unwrap_or(0.0),
                "Td" | "TD" => {
                    let (x, y) = (value(0).unwrap_or(0.0), value(1).unwrap_or(0.0));
                    if operator == "TD" {
                        self.state.line_height = -y;
                    }
                    self.move_line(x, y);
                }
                "Tm" => {
                    if let Some(matrix) = Matrix::of(&operands) {
                        (self.text, self.line) = (matrix, matrix);
                    }
                }
                "T*" => self.move_line(0.0, -self.state.line_height),
                "'" | "\"" => {
                    if operator == "\"" {
                        self.state.between_words = value(0).unwrap_or(0.0);
                        self.state.between_chars = value(1).unwrap_or(0.0);
                    }
                    self.move_line(0.0, -self.state.line_height);
                    self.show(operands.last());
                }
                "Tj" => self.show(operands.first()),
                "TJ" => {
                    let parts = operands.first().and_then(|all| all.as_array().ok());
                    for part in parts.into_iter().flatten() {
                        match number(part) {
                            Some(back) => {
                                let by = -back / 1_000.0 * self.state.size * self.state.stretch;
                                self.text = self.text.moved(by, 0.0);
                            }
                            None => self.show(Some(part)),
                        }
                    }
                }
                "Do" => {
                    let name = operands.first().and_then(|name| name.as_name().ok());
                    self.paint(name.unwrap_or_default(), resources, depth);
                }
                _ => {}
            }
        }
    }

    fn font(&mut self, name: &[u8], resources: &[&'a Dictionary]) -> Option<usize> {
        let doc = self.doc;
        let mut fonts = resources.iter().filter_map(|all| {
            let fonts = all.get_deref(b"Font", doc).and_then(Object::as_dict).ok()?;
            fonts.get_deref(name, doc).and_then(Object::as_dict).ok()
        });
        let font = fonts.next()?;
        // A page can name the same font often.
        if let Some(known) = self.known_fonts.get(&std::ptr::from_ref(font)) {
            return Some(*known);
        }
        self.left.steps = self.left.steps.saturating_sub(300);
        self.fonts.push(Font::new(doc, font, self.left));
        let known = self.fonts.len() - 1;
        self.known_fonts.insert(font, known);
        Some(known)
    }

    fn paint(&mut self, name: &[u8], resources: &[&'a Dictionary], depth: usize) {
        let doc = self.doc;
        let mut found = resources.iter().filter_map(|all| {
            let objects = all
                .get_deref(b"XObject", doc)
                .and_then(Object::as_dict)
                .ok()?;
            objects
                .get_deref(name, doc)
                .and_then(Object::as_stream)
                .ok()
        });
        let Some(object) = found.next() else {
            return;
        };
        match object
            .dict
            .get_deref(b"Subtype", doc)
            .and_then(Object::as_name)
        {
            Ok(b"Image") => {
                let size = |image: &Stream| {
                    let side = |key: &[u8]| image.dict.get_deref(key, doc).and_then(Object::as_i64);
                    let (width, height) = (side(b"Width"), side(b"Height"));
                    width.unwrap_or(0).saturating_mul(height.unwrap_or(0))
                };
                if self.picture.is_none_or(|old| size(old) < size(object)) {
                    self.picture = Some(object);
                }
            }
            Ok(b"Form") if depth < MAX_FORMS => {
                let Some(content) = self.left.unpack(object) else {
                    return;
                };
                let own = object.dict.get_deref(b"Resources", doc);
                let own = own.and_then(Object::as_dict).ok();
                let own: Vec<_> = own.into_iter().chain(resources.iter().copied()).collect();
                let before = (self.state.clone(), self.text, self.line);
                let matrix = object
                    .dict
                    .get_deref(b"Matrix", doc)
                    .and_then(Object::as_array);
                if let Some(matrix) = matrix.ok().and_then(|m| Matrix::of(m)) {
                    self.state.place = matrix.then(self.state.place);
                }
                self.run(&content, &own, depth + 1);
                (self.state, self.text, self.line) = before;
            }
            _ => {}
        }
    }

    fn move_line(&mut self, x: f64, y: f64) {
        self.line = self.line.moved(x, y);
        self.text = self.line;
    }

    fn show(&mut self, string: Option<&Object>) {
        let Some(bytes) = string.and_then(|string| string.as_str().ok()) else {
            return;
        };
        let state = &self.state;
        let Some(font) = state.font.map(|font| &self.fonts[font]) else {
            return;
        };
        let mut wide = 0.0;
        let mut text = String::new();
        let has_gaps = state.between_chars > WIDE * state.size.abs();
        for code in font.codes(bytes) {
            let mut known = font.characters_of(code);
            if known
                .as_ref()
                .is_none_or(|known| known.contains(char::REPLACEMENT_CHARACTER))
            {
                self.unknown += 1;
                known = Some(char::REPLACEMENT_CHARACTER.into());
            }
            let known = known.unwrap_or_default();
            if has_gaps && !text.is_empty() {
                text.push(' ');
            }
            match known.chars().count() > 1 && known.chars().any(is_right_to_left) {
                // The line is turned around later, but this is in the right order.
                true => text.extend(known.chars().rev()),
                false => text.push_str(&known),
            }
            wide += font.width(code) / 1_000.0 * state.size + state.between_chars;
            if code == 32 && !font.has_two_bytes {
                wide += state.between_words;
            }
        }
        let start = self.text.then(state.place).0;
        // The space after the last character is not part of it.
        let end = self
            .text
            .moved((wide - state.between_chars) * state.stretch, 0.0);
        let end = end.then(state.place).0;
        self.text = self.text.moved(wide * state.stretch, 0.0);
        let size = state.size.abs() * start[2].hypot(start[3]);
        let text = text.replace(['\t', '\u{a0}'], " ").replace('\u{ad}', "-");
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        if text.is_empty() {
            return;
        }

        let long = start[0].hypot(start[1]);
        let (cos, sin) = (start[0] / long, start[1] / long);
        if let Some(last) = self.end {
            // How far it is from there, along the line and away from it.
            let (x, y) = (start[4] - last.x, start[5] - last.y);
            let along = x * cos + y * sin;
            let away = (y * cos - x * sin).abs();
            let size = size.max(last.size);
            let goes_back = along < -2.0 * size
                && !text.contains(is_right_to_left)
                && !self
                    .pieces
                    .iter()
                    .any(|piece| piece.text.contains(is_right_to_left));
            if away > 0.6 * size || goes_back {
                self.finish_line();
                self.out.push('\n');
                if away > 1.9 * size {
                    self.out.push('\n');
                }
            }
        }
        self.pieces.push(Piece {
            start: start[4] * cos + start[5] * sin,
            end: end[4] * cos + end[5] * sin,
            size,
            text,
        });
        self.end = Some(End {
            x: end[4],
            y: end[5],
            size,
        });
    }

    fn finish_line(&mut self) {
        let mut pieces = std::mem::take(&mut self.pieces);
        let turn = pieces
            .iter()
            .any(|piece| piece.text.contains(is_right_to_left));
        if turn {
            pieces.sort_by(|a, b| a.start.total_cmp(&b.start));
        }
        let mut line = String::new();
        let mut last: Option<&Piece> = None;
        for piece in &pieces {
            if let Some(last) = last {
                let (gap, size) = (piece.start - last.end, piece.size.max(last.size));
                if gap > COLUMN * size {
                    line.push_str("  ");
                } else if gap > SPACE * size && !line.ends_with(' ') && !piece.text.starts_with(' ')
                {
                    line.push(' ');
                }
            }
            line.push_str(&piece.text);
            last = Some(piece);
        }
        if turn {
            line = in_reading_order(&line);
        }
        // Characters that only say how another one looks, such as one for `fi`.
        for c in line.chars() {
            match c {
                '\u{2e80}'..='\u{2fdf}' | '\u{f900}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}' => {
                    self.out.extend(std::iter::once(c).nfkc());
                }
                c => self.out.push(c),
            }
        }
    }
}

/// Whether it is a letter of a script such as Arabic or Hebrew.
fn is_right_to_left(c: char) -> bool {
    matches!(c, '\u{590}'..='\u{65f}' | '\u{66a}'..='\u{6ef}' | '\u{6fa}'..='\u{8ff}'
        | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}')
}

/// Turns a line from the order in which it is painted, from left to right, into that in which it
/// is read.
fn in_reading_order(line: &str) -> String {
    let count = |of: fn(char) -> bool| line.chars().filter(|c| of(*c)).count();
    let is_left_to_right = |c: char| c.is_alphanumeric() && !is_right_to_left(c);
    let mostly_right =
        count(is_right_to_left) >= count(|c| c.is_alphabetic() && !is_right_to_left(c));
    let mut chars: Vec<char> = line.chars().collect();
    if mostly_right {
        chars.reverse();
    }
    // The parts in the other direction, with what is between two of its letters.
    let is_other = |c: char| match mostly_right {
        true => is_left_to_right(c),
        false => is_right_to_left(c),
    };
    let is_own = |c: char| match mostly_right {
        true => is_right_to_left(c),
        false => is_left_to_right(c),
    };
    let mut turned = vec![mostly_right; chars.len()];
    let mut at = 0;
    while let Some(start) = (at..chars.len()).find(|n| is_other(chars[*n])) {
        let end = (start..chars.len()).find(|n| is_own(chars[*n]));
        let end = end.unwrap_or(chars.len());
        let last = (start..end).rfind(|n| is_other(chars[*n])).unwrap_or(start);
        chars[start..=last].reverse();
        turned[start..=last].fill(!mostly_right);
        at = end;
    }
    // A bracket is painted the way it looks, so it is the other one of its pair.
    const PAIRS: [(char, char); 4] = [('(', ')'), ('[', ']'), ('{', '}'), ('«', '»')];
    for (c, _) in chars.iter_mut().zip(turned).filter(|(_, turned)| *turned) {
        if let Some((open, close)) = PAIRS.iter().find(|(a, b)| c == a || c == b) {
            *c = if c == open { *close } else { *open };
        }
    }
    chars.into_iter().collect()
}

/// The picture as a file, if it is stored as one.
fn jpeg(image: &Stream) -> Option<&[u8]> {
    let filters = image.filters().ok()?;
    (filters == [b"DCTDecode"] && image.content.starts_with(&[0xff, 0xd8]))
        .then_some(image.content.as_slice())
}

fn base64(bytes: &[u8]) -> String {
    const SIGNS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for part in bytes.chunks(3) {
        let all = part.iter().fold(0, |all, b| all << 8 | u32::from(*b)) << (8 * (3 - part.len()));
        for n in 0..4 {
            out.push(match n <= part.len() {
                true => SIGNS[(all >> (18 - 6 * n)) as usize & 63] as char,
                false => '=',
            });
        }
    }
    out
}

/// How wide the characters from the space to `~` are.
const HELVETICA: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722, 722, 667,
    611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667,
    667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500,
    222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];
const TIMES: [u16; 95] = [
    250, 333, 408, 500, 500, 833, 778, 180, 333, 333, 500, 564, 250, 333, 250, 278, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 278, 278, 564, 564, 564, 444, 921, 722, 667, 667, 722, 611,
    556, 722, 722, 333, 389, 722, 611, 889, 722, 722, 556, 722, 667, 556, 611, 722, 722, 944, 722,
    722, 611, 333, 278, 333, 469, 500, 333, 444, 500, 444, 500, 444, 333, 500, 500, 278, 278, 500,
    278, 778, 500, 500, 500, 500, 333, 389, 278, 500, 500, 722, 500, 500, 444, 480, 200, 480, 541,
];

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    struct Maker {
        doc: Document,
        pages: Vec<Object>,
    }

    impl Maker {
        fn new() -> Self {
            let doc = Document::with_version("1.5");
            Self { doc, pages: vec![] }
        }

        fn stream(&mut self, dict: Dictionary, content: impl AsRef<[u8]>) -> Object {
            let stream = Stream::new(dict, content.as_ref().to_vec());
            self.doc.add_object(stream).into()
        }

        fn page(&mut self, fonts: Dictionary, objects: Dictionary, content: impl AsRef<[u8]>) {
            let content = self.stream(Dictionary::new(), content);
            let resources = dictionary! { "Font" => fonts, "XObject" => objects };
            self.pages.push(
                self.doc
                    .add_object(dictionary! {
                        "Type" => "Page", "Contents" => content, "Resources" => resources,
                    })
                    .into(),
            );
        }

        fn file(mut self) -> Vec<u8> {
            let count = self.pages.len() as i64;
            let pages = dictionary! { "Type" => "Pages", "Kids" => self.pages, "Count" => count };
            let pages = self.doc.add_object(pages);
            let root = dictionary! { "Type" => "Catalog", "Pages" => pages };
            let root = self.doc.add_object(root);
            self.doc.trailer.set("Root", root);
            let mut file = Vec::new();
            self.doc.save_to(&mut file).unwrap();
            file
        }

        /// The text of a file with one page.
        fn text(self) -> String {
            let text = read(&self.file()).unwrap().text;
            text.strip_prefix("# Page 1 of 1\n").unwrap().to_string()
        }
    }

    fn helvetica() -> Dictionary {
        dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" }
    }

    /// A page with this content and one font, `F`.
    fn shown(font: Dictionary, content: impl AsRef<[u8]>) -> String {
        let mut pdf = Maker::new();
        pdf.page(dictionary! { "F" => font }, Dictionary::new(), content);
        pdf.text()
    }

    #[test]
    fn places_become_words_lines_and_columns() {
        let text = shown(
            helvetica(),
            "BT /F 10 Tf 12 TL 50 700 Td (One)Tj 25 0 Td (word)Tj 20.6 0 Td (s)Tj ET \
             BT /F 10 Tf 50 688 Td [(Ke)20(rn)-300(ed)]TJ 100 0 Td (far)Tj T* ET \
             BT /F 10 Tf 1 0 0 1 50 640 Tm 12 TL (New)Tj (next)' ET \
             q 0 1 -1 0 300 300 cm BT /F 10 Tf (Up)Tj 20 0 Td (wards)Tj ET Q",
        );
        assert_eq!(text, "One words\nKern ed  far\n\nNew\nnext\n\nUp wards\n\n");
    }

    #[test]
    fn a_font_says_which_characters_its_codes_are() {
        let names = |names: Vec<&str>| {
            let names = names.into_iter().map(Object::from);
            let changes: Vec<Object> = std::iter::once(1.into()).chain(names).collect();
            let mut font = helvetica();
            font.set("Encoding", dictionary! { "Differences" => changes });
            font
        };
        // One name that nobody knows does not spoil the others.
        let font = names(vec!["suppress", "fi", "f_f_i.alt", "uni20AC", "bullet"]);
        let text = shown(font, b"BT /F 9 Tf (A\\001B\\002C\\003D\\004E\\005)Tj ET");
        assert_eq!(text, "A\u{fffd}BfiCffiD€E•\n\n");

        let mut font = helvetica();
        font.set("Subtype", "Type0");
        font.set("Encoding", "Identity-H");
        let below = dictionary! { "Type" => "Font", "Subtype" => "CIDFontType2" };
        font.set("DescendantFonts", vec![Object::from(below)]);
        let content = "BT /F 9 Tf <00010002>Tj ET";
        let text = shown(font.clone(), content);
        assert!(text.contains("can't be read"), "{text}");

        let mut pdf = Maker::new();
        // In one line, with a remark, and without what else belongs around it.
        let table =
            "/CIDInit <</Registry (Adobe)>> def % <0009> \n1 begincodespacerange<0000><FFFF>\
            endcodespacerange 2 beginbfchar<0001><4E2D><0002> <2F42>endbfchar 2 beginbfrange \
            <0003> <0005> <0041> <0006> <0007> [<D83DDE00> <00660069>] endbfrange endcmap";
        let table = pdf.stream(Dictionary::new(), table);
        font.set("ToUnicode", table);
        let content = "BT /F 9 Tf <00010002000300050006000700080001>Tj ET";
        pdf.page(dictionary! { "F" => font }, Dictionary::new(), content);
        assert_eq!(pdf.text(), "中文AC😀fi\u{fffd}中\n\n");
    }

    #[test]
    fn hebrew_and_arabic_are_in_reading_order() {
        // `שלום (abc 12) עולם` from left to right, as a page shows it.
        let line = "םלוע (abc 12) םולש";
        assert_eq!(in_reading_order(line), "שלום (abc 12) עולם");
        assert_eq!(in_reading_order("say םולש (now)"), "say שלום (now)");
        assert_eq!(in_reading_order("(ב) א"), "א (ב)");
    }

    #[test]
    fn a_scan_is_given_as_a_picture() {
        let jpeg = [0xff, 0xd8, 0xff, 0xd9];
        let mut pdf = Maker::new();
        for (filter, content) in [("DCTDecode", &jpeg[..]), ("JPXDecode", b"x")] {
            let image = dictionary! {
                "Subtype" => "Image", "Width" => 900, "Height" => 900, "Filter" => filter,
            };
            let image = pdf.stream(image, content);
            pdf.page(Dictionary::new(), dictionary! { "I" => image }, "/I Do");
        }
        let shown = read(&pdf.file()).unwrap();
        assert_eq!(
            shown.text,
            "# Page 1 of 2\n[this page is a picture: to see it, read only line 2, with start_line 2 and end_line 2]\n\n\
             # Page 2 of 2\n[this page is a picture without text]\n\n"
        );
        let (line, data) = (2, "/9j/2Q==".to_string());
        assert_eq!(shown.pictures, [Picture { line, data }]);
        for (bytes, text) in [("", ""), ("a", "YQ=="), ("ab", "YWI="), ("abc", "YWJj")] {
            assert_eq!(base64(bytes.as_bytes()), text);
        }
    }

    #[test]
    fn a_file_made_to_cause_trouble_ends_soon() {
        // A form that paints itself, many times.
        let mut pdf = Maker::new();
        let id = pdf.doc.new_object_id();
        let own = dictionary! { "XObject" => dictionary! { "X" => id } };
        let form = dictionary! { "Subtype" => "Form", "Resources" => own };
        let content = "/X Do ".repeat(200);
        let form = Stream::new(form, content.into_bytes());
        pdf.doc.objects.insert(id, form.into());
        pdf.page(Dictionary::new(), dictionary! { "X" => id }, "/X Do");
        let started = std::time::Instant::now();
        let read = |file: Vec<u8>| {
            let (steps, unpacked) = (20_000, 1 << 20);
            read_with(&file, Left { steps, unpacked }).unwrap().text
        };
        assert!(read(pdf.file()).contains("too complex"));

        // Much that is packed into little.
        let mut pdf = Maker::new();
        let mut bomb = Stream::new(Dictionary::new(), vec![b' '; 2 << 20]);
        bomb.compress().unwrap();
        let bomb = Object::from(pdf.doc.add_object(bomb));
        for _ in 0..200 {
            let page = dictionary! { "Type" => "Page", "Contents" => bomb.clone() };
            pdf.pages.push(pdf.doc.add_object(page).into());
        }
        assert!(read(pdf.file()).contains("too complex"));

        // Ranges that name every code, over and over.
        for ranges in ["<0> <FFFFFFFF> <0041>", "<0> <FFFFFFFF> <>"] {
            let ranges = format!("beginbfrange {}", ranges.repeat(1_000));
            let mut steps = 20_000;
            assert!(unicode_table(ranges.as_bytes(), &mut steps).len() <= 20_000);
            assert_eq!(steps, 0);
        }
        let widths: Vec<Object> = [0, 65_535, 1]
            .repeat(1_000)
            .into_iter()
            .map(Object::Integer)
            .collect();
        let below = dictionary! { "W" => widths };
        let font = dictionary! { "DescendantFonts" => vec![Object::from(below)] };
        let (doc, mut steps) = (Document::new(), 200_000);
        let mut left = Left { steps, unpacked: 0 };
        let mut font_read = Font::new(&doc, &font, &mut left);
        font_read.read_glyph_widths(&doc, &font, &mut steps);
        assert_eq!(steps, 0);

        let deep = format!("{}{}", "[".repeat(20_000), "]".repeat(20_000));
        assert_eq!(shown(helvetica(), deep), "[no text]\n\n");
        let states = "q ".repeat(1_000) + &"Q ".repeat(1_000) + "BT /F 9 Tf (a)Tj ET";
        assert_eq!(shown(helvetica(), states), "a\n\n");
        // Numbers that are none of a page.
        let odd = "BT /F 1e38 Tf 0 0 0 0 0 0 Tm (a)Tj /F 0 Tf (b)Tj 1e38 1e38 Td (c)Tj ET";
        assert!(shown(helvetica(), odd).contains('c'));
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());

        for damaged in [
            "%PDF-1.5\n",
            "%PDF-1.5\n1 0 obj <<",
            "%PDF-1.5\nstartxref\n9999\n%%EOF",
        ] {
            assert!(super::read(damaged.as_bytes()).is_err());
        }
    }
}

//! One face per *font*, for the whole document, instead of one per page.
//!
//! A page's font is built from the glyphs that page drew, so every page mints a
//! new family and every page registers a new `@font-face`. Registering a face
//! re-lays-out the document it lands in: Blink's font-update invalidation walks
//! the whole document, measured at 112.9 ms and 3347 "fonts changed" nodes for a
//! single face added to a document holding a 15-page paper. That is what used to
//! force every page into a frame of its own, and with the frame went selection
//! across pages, find-in-page over the paper, and a caret.
//!
//! A font built from the *program* is not limited that way - it can hold every
//! glyph the font has - so one face serves the whole document. What a program
//! cannot say is which *character* each glyph is written as, because that is the
//! PDF's encoding rather than the font's, so the plan walks the document once,
//! drawing nothing, and collects the glyph ids and the codes they were drawn
//! for. The *letters* behind a ligature come from the font dictionaries instead
//! (`program.rs`): `/Differences` names the glyph `fi`, and a `/ToUnicode` entry
//! longer than one character spells it out, which is both cheaper and more
//! faithful than laying the page's characters over its glyphs to work out which
//! ones a glyph swallowed.
//!
//! Walking the display list is not optional, because three of the four corpus
//! documents draw a *substituted* face - no program at all - on nearly every
//! page: only a page handle can draw those glyphs, and only the display list
//! says which ones a page used.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::num::NonZero;
use std::rc::Rc;

use mupdf::pdf::PdfPage;
use mupdf::{
    BlendMode, ColorParams, Colorspace, Device, Document, Error, Font, Function, Image, Matrix,
    NativeDevice, Path, PathWalker, Rect, Shade, StrokeState, Text,
};

use super::build::{build_font, Cmd, Ligature, OutlineGlyph, PUA_BASE, PUA_LIMIT};
use super::program::{page_encodings, page_fonts, FontEncoding, FontResource};
use crate::util::{base64, char_count, Digest, OrderedMap};

/// A built face, and everything a host needs to install it.
#[derive(Clone, Debug)]
pub struct Face {
    /// The CSS family the `<text>` elements name.
    pub family: String,
    /// A complete `@font-face` rule, sans the surrounding `<style>` element.
    ///
    /// Its `src` names [`Face::uri`] and not the face's bytes: the core has no
    /// URL namespace to serve a font from, so the rule says *where* the face is
    /// and the host puts its own URL there - `blob:` in a browser, a path beside
    /// the page in a reader that writes one.
    pub css: String,
    /// What [`Face::css`] names the face as, relative to the document that got
    /// the rule: `wpdf-<hash>.woff`. Unique to the face, so a host can serve it
    /// and put its own URL in the rule's place without guessing which face a
    /// rule is about.
    pub uri: String,
    /// The media type of the bytes at [`Face::uri`].
    pub mime: &'static str,
    /// Container the bytes are in: `woff`, or the raw OpenType/CFF font.
    pub format: &'static str,
    /// Size of [`Face::payload`] in bytes.
    pub bytes: usize,
    pub glyph_count: usize,
    /// The compiled font, as `build_font` wrote it. Kept because `dump` holds a
    /// face to the outlines it was built from, which is a question about the
    /// OpenType the glyphs went into rather than about a container.
    pub data: Vec<u8>,
    /// The bytes a host serves at [`Face::uri`]: the same font, in `format`.
    pub payload: Vec<u8>,
    /// The rule with the bytes inline, built the first time a page that has to
    /// stand alone asks for one. A page drawn before the plan is ready carries
    /// its own faces, and a standalone SVG is opened with no host to serve them,
    /// so that form has to exist - but it is base64 and 4/3 the size, so a
    /// document whose faces are served never builds it at all.
    embedded: OnceCell<String>,
}

impl Face {
    /// The rule with the face's bytes in it, for a page with no host to serve it.
    pub fn embedded_css(&self) -> &str {
        self.embedded.get_or_init(|| {
            format!(
                "@font-face{{font-family:'{}';src:url(data:{};base64,{}) format('{}');\
                 font-weight:normal;font-style:normal;font-display:block}}",
                self.family,
                self.mime,
                base64(&self.payload),
                self.format,
            )
        })
    }
}

/// One face's input: what it was compiled from, glyph by glyph.
pub struct CompiledFace {
    pub family: String,
    pub data: Vec<u8>,
    /// (source gid, the codes it is reachable under, its outline in em units,
    /// the advance the source declared).
    pub glyphs: Vec<(u32, Vec<u32>, Vec<Cmd>, Option<f32>)>,
    /// (output gid, the letters it draws together) for every ligature the face
    /// has a `liga` rule for. Sorted by gid, so a dump's manifest is stable.
    pub ligatures: Vec<(u32, String)>,
}

/// A font a page drew with, as the display list sees it.
struct FontUse {
    key: String,
    buffer_id: Option<String>,
    name: String,
    /// The handle, held for drawing glyphs out of MuPDF / FreeType.
    font: Font,
    /// Additional `Font` handles sharing the same `key` kept alive for the page run so `by_ptr` stays valid.
    kept: Vec<Font>,
    /// Every gid the page drew from this font, once, in the order they were met.
    /// A page draws the same letter thousands of times and the plan wants each
    /// glyph once, so the membership is kept beside the list rather than
    /// searched for in it.
    gids: Vec<u32>,
    /// Membership for `gids`, which is what keeps the list to one entry a glyph.
    present: HashSet<u32>,
    /// gid -> the first code the page drew it for, as the per-page fonts had it.
    codes: OrderedMap<u32, u32>,
    /// gid -> the letters, where the code the display list reported *is* a
    /// ligature character. The document's own dictionaries are the other source,
    /// and they are read after the page is interpreted, from the font's
    /// resources rather than from here.
    ligature: OrderedMap<u32, &'static str>,
}

/// One font of the document, and everything the plan knows about it.
struct Entry {
    key: String,
    name: String,
    /// gid -> the outline in em units, or `None` for a glyph that is blank.
    outlines: HashMap<u32, Option<Vec<Cmd>>>,
    /// Type 3 gids that cannot be compiled into a CFF glyph (e.g. colored `d0`,
    /// bitmap image masks, strokes, even-odd fills) and must be replayed directly.
    unoutlineable: HashSet<u32>,
    /// Every gid the document drew from this font, codes or not.
    seen: HashSet<u32>,
    advances: HashMap<u32, f32>,
    /// Every (code, gid) the pages drew, in the order they were met.
    ///
    /// A code is not a key to one glyph: a document can draw the `f` of a word
    /// and its `fi` ligature with the same code (`f` is what pdfTeX writes for
    /// the ligature), and a plain code -> gid map would keep only the last of
    /// them and give the others a private-use code of their own.
    by_code: OrderedMap<(u32, u32), ()>,
    /// gid -> every code it was drawn for, in the order they were met.
    codes_by_gid: OrderedMap<u32, Vec<u32>>,
    /// gid -> the letters a ligature glyph stands for.
    letters: OrderedMap<u32, String>,
    /// gid -> the code the text is written as. Decided when the font is built.
    code_of: HashMap<u32, u32>,
    /// The glyphs the face has nothing to draw for: a space, and any other glyph
    /// that is blank. They are real glyphs the page may have placed, but a
    /// character written for one is a character the page's own text does not
    /// have - `svg.rs` says why that matters.
    blank: HashSet<u32>,
    /// gid -> the letters the text is written as, for a ligature the built face
    /// has a `liga` rule for.
    letters_of: HashMap<u32, String>,
    face: Option<usize>,
    signature: String,
}

/// What the SVG device asks of the plan: which face draws a page's font, and how
/// a glyph of it is written as text.
pub struct FontPlanRef<'a> {
    pub family: &'a str,
    pub code_of: &'a HashMap<u32, u32>,
    pub blank: &'a HashSet<u32>,
    pub letters_of: &'a HashMap<u32, String>,
}

pub struct Plan {
    entries: Vec<Entry>,
    by_key: HashMap<String, usize>,
    /// Font dictionaries already read, by the resource's indirect object. A
    /// program is the largest thing a PDF embeds and a page names the same one
    /// over and over, so reading one is what the walk spends its time on when it
    /// is not interpreting a page.
    resources: HashMap<i32, Rc<FontResource>>,
    /// Encodings already read, by the resource's indirect object.
    encodings: HashMap<i32, Rc<FontEncoding>>,
    faces: Vec<Face>,
    complete: bool,
    warned: Vec<String>,
    /// Pages walked so far, and how many there are to walk.
    next_page: i32,
    total_pages: i32,
}

impl Default for Plan {
    fn default() -> Self {
        Self::new()
    }
}

impl Plan {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            by_key: HashMap::new(),
            resources: HashMap::new(),
            encodings: HashMap::new(),
            faces: Vec::new(),
            complete: false,
            warned: Vec::new(),
            next_page: 0,
            total_pages: 0,
        }
    }

    /// True once every page has been walked, so no font can appear later.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// How far the walk has got, in pages.
    pub fn walked_pages(&self) -> i32 {
        self.next_page
    }

    /// How many pages the walk has to get through.
    pub fn total_pages(&self) -> i32 {
        self.total_pages
    }

    /// Every face the plan built, for a host that registers them all at once.
    pub fn faces(&self) -> &[Face] {
        &self.faces
    }

    /// Every `@font-face` rule, in the order the faces were built.
    ///
    /// Each rule names its face by URI, and the bytes behind every one of those
    /// URIs are [`Face::payload`] - a host serves them and puts its own URL in
    /// the rule, which is what keeps a quarter of a megabyte of font out of the
    /// stylesheet it writes into the document.
    pub fn stylesheet(&self) -> String {
        self.faces
            .iter()
            .map(|f| f.css.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn warnings(&self) -> &[String] {
        &self.warned
    }

    /// Every face and the glyphs it was compiled from, for a test that wants to
    /// hold the compiled font to its input.
    ///
    /// The codes are the cmap's, rebuilt the way `compile` built it: a glyph
    /// owns the code it was named with, and every other code it was drawn for is
    /// added only where no glyph has claimed it.
    pub fn compiled_faces(&self) -> Vec<CompiledFace> {
        let mut out = Vec::new();
        for entry in &self.entries {
            let Some(face) = entry.face.and_then(|i| self.faces.get(i)) else {
                continue;
            };
            let mut gids: Vec<u32> = entry.outlines.keys().copied().collect();
            gids.sort_unstable();

            let mut claimed: HashMap<u32, u32> = HashMap::new();
            for gid in &gids {
                if let Some(code) = entry.code_of.get(gid) {
                    claimed.entry(*code).or_insert(*gid);
                }
            }
            for gid in &gids {
                for code in entry.codes_by_gid.get(gid).cloned().unwrap_or_default() {
                    claimed.entry(code).or_insert(*gid);
                }
            }
            let mut codes_of: HashMap<u32, Vec<u32>> = HashMap::new();
            for (code, gid) in claimed {
                codes_of.entry(gid).or_default().push(code);
            }

            let glyphs = gids
                .into_iter()
                .filter_map(|gid| {
                    let mut codes = codes_of.remove(&gid)?;
                    codes.sort_unstable();
                    Some((
                        gid,
                        codes,
                        entry.outlines.get(&gid).and_then(|o| o.clone()).unwrap_or_default(),
                        entry.advances.get(&gid).copied(),
                    ))
                })
                .collect();
            let mut ligatures: Vec<(u32, String)> = entry
                .letters_of
                .iter()
                .map(|(gid, text)| (*gid, text.clone()))
                .collect();
            ligatures.sort_unstable_by_key(|(gid, _)| *gid);
            out.push(CompiledFace {
                family: face.family.clone(),
                data: face.data.clone(),
                glyphs,
                ligatures,
            });
        }
        out
    }

    /// Every entry, as (name, drawn gids, outlines, drawn code-glyph pairs, gids
    /// with codes, ligature-named gids, coded gids). For diagnosing what a
    /// document's fonts became.
    pub fn debug_entries(&self) -> Vec<(String, usize, usize, usize, usize, usize, usize)> {
        self.entries
            .iter()
            .map(|e| {
                (
                    e.name.clone(),
                    e.seen.len(),
                    e.outlines.len(),
                    e.by_code.len(),
                    e.codes_by_gid.len(),
                    e.letters.len(),
                    e.code_of.len(),
                )
            })
            .collect()
    }

    /// The `@font-face` rule of the face that draws an entry, with its bytes in
    /// it - what a page that has to stand alone carries, since nothing is going
    /// to serve a URI it names.
    pub fn face_css(&self, entry: usize) -> Option<&str> {
        let entry = self.entries.get(entry)?;
        Some(self.faces.get(entry.face?)?.embedded_css())
    }

    /// The face that draws one of a page's fonts, or `None` when the plan has
    /// nothing for it and its glyphs have to stay outlines.
    pub fn face_for(&self, entry: usize) -> Option<FontPlanRef<'_>> {
        let entry = self.entries.get(entry)?;
        let family = self.faces.get(entry.face?)?.family.as_str();
        Some(FontPlanRef {
            family,
            code_of: &entry.code_of,
            blank: &entry.blank,
            letters_of: &entry.letters_of,
        })
    }

    /// The plan's entry for a live MuPDF font handle, keyed by program identity rather than name.
    pub fn entry_for_font(&self, font: &Font) -> Option<usize> {
        let key = crate::ffi::font_key(font);
        self.by_key.get(&key).copied()
    }

    /* ---------------------------------------------------------------- */

    /// Walk the document and build its faces.
    ///
    /// The whole walk is one pass: what a page drew, which code each glyph stood
    /// for, and the outlines of the glyphs no earlier page had drawn.
    pub fn walk(&mut self, doc: &Document) -> Result<(), Error> {
        self.start(doc)?;
        self.step(doc, 0)?;
        Ok(())
    }

    /// Begin a walk: count the pages and start at the first.
    ///
    /// Separate from [`step`](Plan::step) because a host that draws in a browser
    /// cannot afford to walk a 756-page document in one call: [`walk`](Plan::walk)
    /// is `start` and then one `step` with no budget, and the wasm bridge is
    /// `start` and then a `step` per turn, so the page stays alive while the
    /// document is read.
    pub fn start(&mut self, doc: &Document) -> Result<(), Error> {
        self.total_pages = doc.page_count()?;
        self.next_page = 0;
        self.complete = false;
        Ok(())
    }

    /// Walk up to `budget` more pages, or all of them when `budget` is not
    /// positive, and say whether the plan is finished.
    ///
    /// A page that cannot be read is a warning and not a failure: the font it
    /// would have contributed is simply not planned, and every glyph of it stays
    /// an outline, which always renders correctly.
    pub fn step(&mut self, doc: &Document, budget: i32) -> Result<bool, Error> {
        if self.complete {
            return Ok(true);
        }
        let end = if budget <= 0 {
            self.total_pages
        } else {
            self.next_page.saturating_add(budget).min(self.total_pages)
        };
        while self.next_page < end {
            let index = self.next_page;
            self.next_page += 1;
            if let Err(error) = self.walk_page(doc, index) {
                self.warned
                    .push(format!("page {index} could not be planned: {error}"));
            }
        }
        if self.next_page >= self.total_pages {
            self.build();
            self.complete = true;
        }
        Ok(self.complete)
    }

    fn walk_page(&mut self, doc: &Document, index: i32) -> Result<(), Error> {
        let page = PdfPage::try_from(doc.load_page(index)?)?;
        // What the page's dictionaries say, read once for the document: a page
        // names the same fonts as the last one, and reading a font means
        // inflating its program.
        let fonts = page_fonts(&page, &mut self.resources);

        let collector = Rc::new(RefCell::new(Collector::new()));
        {
            let target = Device::from_native(collector.clone())?;
            page.run(&target, &Matrix::IDENTITY)?;
        }
        let collector = match Rc::try_unwrap(collector) {
            Ok(cell) => cell.into_inner(),
            Err(shared) => std::mem::take(&mut *shared.borrow_mut()),
        };

        let encodings = page_encodings(&fonts, &mut self.encodings);

        for font in collector.fonts.iter() {
            let entry = self.entry_index(font.key.clone(), &font.name);
            let slot = &mut self.entries[entry];

            for gid in &font.gids {
                slot.seen.insert(*gid);
            }
            // `font.codes` is gid -> the code the page drew it for; the entry
            // keeps both directions, because the cmap is built one way and the
            // letters are looked up the other.
            for (gid, code) in font.codes.iter() {
                slot.by_code.set((*code, *gid), ());
                let codes = slot.codes_by_gid.entry_default(*gid);
                if !codes.contains(code) {
                    codes.push(*code);
                }
            }
            // The letters of a ligature, from the code the display list reported
            // and then from the document's own dictionaries, in the order the
            // glyphs were drawn: the entry keeps the first page to name one, and
            // the order it keeps them in is what the face is named from.
            let encoding = font
                .buffer_id
                .as_deref()
                .and_then(|id| encodings.get(id));
            for gid in &font.gids {
                let from_code = font.ligature.get(gid);
                let from_dictionary = encoding.and_then(|e| e.get(gid));
                let Some(text) = from_code
                    .map(|text| *text)
                    .or_else(|| from_dictionary.map(|text| text.as_str()))
                else {
                    continue;
                };
                if !slot.letters.contains_key(gid) {
                    slot.letters.set(*gid, text.to_string());
                }
            }

            // Draw any glyph outlines not yet collected from MuPDF's own `Font`
            // handle so embedded and substituted fonts use the exact face that
            // rendered the page.
            let fresh: Vec<u32> = font
                .gids
                .iter()
                .copied()
                .filter(|gid| !slot.outlines.contains_key(gid) && !slot.unoutlineable.contains(gid))
                .collect();
            if !fresh.is_empty() {
                let drawn = draw_glyphs(&font.font, &fresh);
                for (gid, cmds) in drawn.outlines {
                    slot.outlines.insert(gid, cmds);
                }
                for (gid, advance) in drawn.advances {
                    slot.advances.insert(gid, advance);
                }
                for gid in drawn.unoutlineable {
                    slot.unoutlineable.insert(gid);
                }
            }
        }
        Ok(())
    }

    /// The index of the entry for a font, creating it the first time the font is
    /// met.
    fn entry_index(&mut self, key: String, name: &str) -> usize {
        if let Some(index) = self.by_key.get(&key) {
            return *index;
        }
        let index = self.entries.len();
        self.by_key.insert(key.clone(), index);
        self.entries.push(Entry {
            key,
            name: name.to_string(),
            outlines: HashMap::new(),
            unoutlineable: HashSet::new(),
            seen: HashSet::new(),
            advances: HashMap::new(),
            by_code: OrderedMap::new(),
            codes_by_gid: OrderedMap::new(),
            letters: OrderedMap::new(),
            code_of: HashMap::new(),
            blank: HashSet::new(),
            letters_of: HashMap::new(),
            face: None,
            signature: String::new(),
        });
        index
    }

    /// Compile every face.
    fn build(&mut self) {
        for index in 0..self.entries.len() {
            self.compile(index);
        }
    }

    /// Decide what every glyph of one font is written as, and build the face.
    fn compile(&mut self, index: usize) {
        let gids: Vec<u32> = {
            let mut gids: Vec<u32> = self.entries[index].outlines.keys().copied().collect();
            gids.sort_unstable();
            gids
        };
        if gids.is_empty() {
            return;
        }
        // Which of them there is nothing to draw for. Read from the outlines
        // rather than from the font builder's output, because this is what the
        // page itself drew: a glyph whose outline is empty leaves no mark.
        let blank: HashSet<u32> = gids
            .iter()
            .copied()
            .filter(|gid| {
                self.entries[index]
                    .outlines
                    .get(gid)
                    .and_then(|o| o.as_ref())
                    .map(|cmds| cmds.is_empty())
                    .unwrap_or(true)
            })
            .collect();
        // What this face is, hashed from the outlines' own numbers: spelling a
        // glyph out as text costs a `format!` per path command, and a
        // specification's faces hold hundreds of thousands of them.
        let signature = {
            let mut digest = Digest::new();
            for gid in &gids {
                digest.u32(*gid);
                if let Some(Some(cmds)) = self.entries[index].outlines.get(gid) {
                    for cmd in cmds {
                        hash_cmd(&mut digest, *cmd);
                    }
                }
                if let Some(codes) = self.entries[index].codes_by_gid.get(gid) {
                    for code in codes {
                        digest.u32(*code);
                    }
                }
                digest.end_field();
            }
            digest.name()
        };
        if self.entries[index].face.is_some() && self.entries[index].signature == signature {
            return;
        }
        // A code belongs to one glyph or it belongs to none: a program used with
        // two encodings can name the same code for two different glyphs, and a
        // cmap that guessed would draw the wrong letter. Decided from scratch, so
        // a font that grew is a font that is encoded again rather than one
        // carrying the answers of an earlier, smaller self.
        let entry = &mut self.entries[index];
        entry.blank = blank;
        entry.code_of.clear();
        entry.letters_of.clear();
        let mut assigned: HashSet<u32> = HashSet::new();
        // A glyph that stands for several letters is not the letter the display
        // list named it with: `fi` arrives as `f` from a document that names a
        // ligature after its first letter, and a font that took that `f` would
        // take it away from the real `f`.
        let by_code: Vec<(u32, u32)> = entry.by_code.iter().map(|(&(c, g), _)| (c, g)).collect();
        for (code, gid) in by_code {
            if !entry.outlines.contains_key(&gid)
                || entry.letters.contains_key(&gid)
                || assigned.contains(&code)
            {
                continue;
            }
            entry.code_of.insert(gid, code);
            assigned.insert(code);
        }
        // A ligature keeps the one character Unicode has for it, so the glyph is
        // reachable by name as well as by its letters.
        let letters: Vec<(u32, String)> = entry
            .letters
            .iter()
            .map(|(gid, text)| (*gid, text.clone()))
            .collect();
        for (gid, text) in letters {
            if !entry.outlines.contains_key(&gid) {
                continue;
            }
            let Some(code) = ligature_code(&text) else {
                continue;
            };
            if assigned.contains(&code) {
                continue;
            }
            entry.code_of.insert(gid, code);
            assigned.insert(code);
        }
        // Anything left is reachable by a private-use code: every glyph the
        // document wrote a character for is one the browser can be asked to draw.
        // A glyph no page could name at all is *not* - MuPDF reports no character
        // for it, and inventing one would put a private-use character into the
        // text where the per-page pipeline left an outline.
        let mut next_pua = PUA_BASE;
        for gid in &gids {
            if entry.code_of.contains_key(gid) {
                continue;
            }
            let named = entry
                .codes_by_gid
                .get(gid)
                .map(|c| !c.is_empty())
                .unwrap_or(false)
                || entry.letters.contains_key(gid);
            if !named {
                continue;
            }
            while next_pua <= PUA_LIMIT && assigned.contains(&next_pua) {
                next_pua += 1;
            }
            if next_pua > PUA_LIMIT {
                continue;
            }
            entry.code_of.insert(*gid, next_pua);
            assigned.insert(next_pua);
            next_pua += 1;
        }

        // The cmap is built here rather than handed to the font builder, because
        // a code has to reach exactly one glyph. Every code a glyph was drawn
        // with goes in - a page that asks for it under its own name must find it
        // - but a code another glyph already owns is *left out*, not written
        // twice: the writer keeps the last glyph to claim one, so a second claim
        // draws the wrong letter.
        let mut cmap: OrderedMap<u32, u32> = OrderedMap::new();
        for gid in &gids {
            if let Some(code) = entry.code_of.get(gid) {
                if !cmap.contains_key(code) {
                    cmap.set(*code, *gid);
                }
            }
        }
        for gid in &gids {
            for code in entry.codes_by_gid.get(gid).cloned().unwrap_or_default() {
                if !cmap.contains_key(&code) {
                    cmap.set(code, *gid);
                }
            }
        }
        let mut codes_of: OrderedMap<u32, Vec<u32>> = OrderedMap::new();
        for (code, gid) in cmap.iter() {
            let list = codes_of.entry_default(*gid);
            list.push(*code);
        }

        // What the shaper will look up when it reads the letters of a ligature:
        // the cmap as the font is about to be written, backwards. A letter this
        // font has no glyph for is one the browser could not lay out, so the rule
        // is not written for it and the glyph stays reachable under its own
        // character.
        let mut by_code_out: HashMap<u32, u32> = HashMap::new();
        for (code, gid) in cmap.iter() {
            by_code_out.insert(*code, *gid);
        }
        let mut ligatures: Vec<Ligature> = Vec::new();
        let letters: Vec<(u32, String)> = entry
            .letters
            .iter()
            .map(|(gid, text)| (*gid, text.clone()))
            .collect();
        for (gid, text) in letters {
            if !codes_of.contains_key(&gid) || char_count(&text) < 2 {
                continue;
            }
            let mut components: Vec<u32> = Vec::new();
            let mut complete = true;
            for ch in text.chars() {
                let Some(component) = by_code_out.get(&(ch as u32)).copied() else {
                    complete = false;
                    break;
                };
                if component == gid || components.contains(&component) {
                    complete = false;
                    break;
                }
                components.push(component);
            }
            if !complete {
                continue;
            }
            ligatures.push(Ligature {
                letters: components,
                by: gid,
            });
            entry.letters_of.insert(gid, text);
        }

        let mut glyphs: Vec<OutlineGlyph> = Vec::new();
        for gid in &gids {
            let Some(codes) = codes_of.get(gid) else {
                continue;
            };
            if codes.is_empty() {
                continue;
            }
            glyphs.push(OutlineGlyph {
                gid: *gid,
                cmds: entry
                    .outlines
                    .get(gid)
                    .and_then(|o| o.clone())
                    .unwrap_or_default(),
                codes: codes.clone(),
                advance_em: entry.advances.get(gid).copied(),
            });
        }
        if glyphs.is_empty() {
            return;
        }

        // The name *is* the face: it is what a page's `<text>` names and what
        // the URI is built from, so it is a hash of everything the face holds -
        // the program it came from, the glyphs, the codes they answer to, and
        // the ligatures written for them.
        let mut digest = Digest::new();
        // The program comes first: two subsets of one font are different faces
        // even when they draw the same glyphs under the same codes.
        digest.bytes(entry.key.as_bytes());
        digest.end_field();
        for g in &glyphs {
            digest.u32(g.gid);
            for code in &g.codes {
                digest.u32(*code);
            }
            for cmd in &g.cmds {
                hash_cmd(&mut digest, *cmd);
            }
            digest.end_field();
        }
        for ligature in &ligatures {
            digest.u32(ligature.by);
            for gid in &ligature.letters {
                digest.u32(*gid);
            }
            digest.end_field();
        }
        let family = format!("wpdf-{}", digest.name());
        let Some(built) = build_font(&glyphs, &ligatures, &family, 1000) else {
            return;
        };
        // WOFF where deflating helps, which is nearly always: the face is handed
        // over as one blob per document and served from a URI, so the container
        // is the whole of what a browser has to fetch for it.
        let (payload, format, mime, label, ext) = match super::woff::encode(&built.data) {
            Some(woff) => (woff, "woff", "font/woff", "woff", "woff"),
            None => (built.data.clone(), "opentype", "font/otf", "opentype", "otf"),
        };
        // The family is already a content hash, so the URI it names is unique to
        // this face and stable for this document.
        let uri = format!("{family}.{ext}");
        let css = format!(
            "@font-face{{font-family:'{family}';src:url(\"{uri}\") format('{label}');\
             font-weight:normal;font-style:normal;font-display:block}}"
        );
        let face = Face {
            family,
            css,
            uri,
            mime,
            format,
            bytes: payload.len(),
            glyph_count: built.glyph_count,
            data: built.data.clone(),
            payload,
            embedded: OnceCell::new(),
        };
        self.faces.push(face);
        let entry = &mut self.entries[index];
        entry.face = Some(self.faces.len() - 1);
        entry.signature = signature;
    }
}

/// Feed one outline command into a digest, tagged so that two commands of
/// different kinds cannot read as one.
fn hash_cmd(digest: &mut Digest, cmd: Cmd) {
    match cmd {
        Cmd::Move(x, y) => {
            digest.u32(0);
            digest.f32(x);
            digest.f32(y);
        }
        Cmd::Line(x, y) => {
            digest.u32(1);
            digest.f32(x);
            digest.f32(y);
        }
        Cmd::Curve(cx1, cy1, cx2, cy2, x, y) => {
            digest.u32(2);
            for value in [cx1, cy1, cx2, cy2, x, y] {
                digest.f32(value);
            }
        }
        Cmd::Close => digest.u32(3),
    }
}

/// The letters each ligature character stands for, by code point.
fn ligature_code(letters: &str) -> Option<u32> {
    Some(match letters {
        "ff" => 0xfb00,
        "fi" => 0xfb01,
        "fl" => 0xfb02,
        "ffi" => 0xfb03,
        "ffl" => 0xfb04,
        "\u{17f}t" => 0xfb05,
        "st" => 0xfb06,
        _ => return None,
    })
}

/// The letters a ligature *character* stands for, by code point, as the PDF's
/// own encoding may have stated it.
///
/// It is the only source of a ligature's letters for a font with no program - a
/// substituted face, which three of the corpus's four documents draw on nearly
/// every page - because there are no glyph names to read. The document's own
/// dictionaries are the other source, for the case a producer writes the
/// ligature's *first* letter as the code (`f` for the `fi` glyph, which is what
/// pdfTeX does), so the code says nothing and `/Differences` or `/ToUnicode`
/// says everything.
fn ligature_letters(code: u32) -> Option<&'static str> {
    super::program::ligature_letters(code)
}

/* ------------------------------------------------------------------ */
/* drawing glyphs out of a font                                        */

pub struct Drawn {
    /// gid -> the outline, or `None` for a glyph that draws nothing.
    pub outlines: HashMap<u32, Option<Vec<Cmd>>>,
    pub advances: HashMap<u32, f32>,
    pub unoutlineable: HashSet<u32>,
}

/// Ask MuPDF to draw every glyph, and read the paths back.
///
/// `Font::outline_glyph` goes through FreeType exactly as the page's own drawing
/// did, so the outline that comes back is the one the page would have shown -
/// not a re-interpretation of a charstring. For Type 3 fonts (`t3procs` != null),
/// FreeType has no face, so uncolored vector glyphs are collected by replaying
/// their prepared Type 3 display lists under `t3matrix`. The path is in em units
/// (1.0 is one em, y up), which is the space the font builder works in.
pub fn draw_glyphs(font: &Font, gids: &[u32]) -> Drawn {
    let mut outlines = HashMap::new();
    let mut advances = HashMap::new();
    let mut unoutlineable = HashSet::new();
    let is_t3 = crate::ffi::is_type3(font);
    for gid in gids {
        if outlines.contains_key(gid) || unoutlineable.contains(gid) {
            continue;
        }
        // MuPDF reports -1 for a glyph it could not resolve.
        if *gid > i32::MAX as u32 {
            continue;
        }
        let gid_i = *gid as i32;
        if let Ok(advance) = font.advance_glyph(gid_i) {
            if advance.is_finite() && advance > 0.0 {
                advances.insert(*gid, advance);
            }
        }
        if is_t3 {
            match crate::ffi::t3_glyph(font, gid_i) {
                crate::ffi::T3GlyphLookup::Missing => {
                    unoutlineable.insert(*gid);
                }
                crate::ffi::T3GlyphLookup::Empty => {
                    outlines.insert(*gid, None);
                }
                crate::ffi::T3GlyphLookup::Glyph(t3) => {
                    if !t3.is_uncolored() {
                        unoutlineable.insert(*gid);
                        continue;
                    }
                    let collector = Rc::new(RefCell::new(T3OutlineCollector::default()));
                    let ok = Device::from_native(collector.clone())
                        .and_then(|dev| t3.list.run(&dev, &t3.matrix, Rect::INF))
                        .is_ok();
                    let collected = match Rc::try_unwrap(collector) {
                        Ok(cell) => cell.into_inner(),
                        Err(shared) => std::mem::take(&mut *shared.borrow_mut()),
                    };
                    if ok && !collected.unsupported {
                        let cmds = if collected.cmds.is_empty() {
                            None
                        } else {
                            Some(collected.cmds)
                        };
                        outlines.insert(*gid, cmds);
                    } else {
                        unoutlineable.insert(*gid);
                    }
                }
            }
            continue;
        }
        let cmds = match font.outline_glyph(gid_i) {
            Ok(Some(path)) => {
                let mut collector = CmdCollector(Vec::new());
                if path.walk(&mut collector).is_ok() {
                    Some(collector.0)
                } else {
                    None
                }
            }
            Ok(None) => None,
            Err(_) => continue,
        };
        outlines.insert(*gid, cmds);
    }
    Drawn {
        outlines,
        advances,
        unoutlineable,
    }
}

/// Collects simple non-zero-filled vector paths from a Type 3 glyph display list.
#[derive(Default)]
struct T3OutlineCollector {
    cmds: Vec<Cmd>,
    unsupported: bool,
}

impl NativeDevice for T3OutlineCollector {
    fn fill_path(
        &mut self,
        path: &Path,
        even_odd: bool,
        ctm: Matrix,
        _cs: &Colorspace,
        _color: &[f32],
        alpha: f32,
        _cp: ColorParams,
    ) {
        if self.unsupported {
            return;
        }
        if even_odd
            || alpha < 1.0
            || ![ctm.a, ctm.b, ctm.c, ctm.d, ctm.e, ctm.f]
                .into_iter()
                .all(f32::is_finite)
        {
            self.unsupported = true;
            return;
        }
        let mut walker = TransformedCmdCollector {
            ctm,
            cmds: Vec::new(),
            overflow: false,
        };
        if path.walk(&mut walker).is_err() || walker.overflow {
            self.unsupported = true;
            return;
        }
        self.cmds.extend(walker.cmds);
    }

    fn stroke_path(
        &mut self,
        _path: &Path,
        _stroke: &StrokeState,
        _ctm: Matrix,
        _cs: &Colorspace,
        _color: &[f32],
        _alpha: f32,
        _cp: ColorParams,
    ) {
        self.unsupported = true;
    }

    fn clip_path(&mut self, _path: &Path, _even_odd: bool, _ctm: Matrix, _scissor: Rect) {
        self.unsupported = true;
    }

    fn clip_stroke_path(
        &mut self,
        _path: &Path,
        _stroke: &StrokeState,
        _ctm: Matrix,
        _scissor: Rect,
    ) {
        self.unsupported = true;
    }

    fn fill_text(
        &mut self,
        _text: &Text,
        _ctm: Matrix,
        _cs: &Colorspace,
        _color: &[f32],
        _alpha: f32,
        _cp: ColorParams,
    ) {
        self.unsupported = true;
    }

    fn stroke_text(
        &mut self,
        _text: &Text,
        _stroke: &StrokeState,
        _ctm: Matrix,
        _cs: &Colorspace,
        _color: &[f32],
        _alpha: f32,
        _cp: ColorParams,
    ) {
        self.unsupported = true;
    }

    fn clip_text(&mut self, _text: &Text, _ctm: Matrix, _scissor: Rect) {
        self.unsupported = true;
    }

    fn clip_stroke_text(
        &mut self,
        _text: &Text,
        _stroke: &StrokeState,
        _ctm: Matrix,
        _scissor: Rect,
    ) {
        self.unsupported = true;
    }

    fn fill_shade(&mut self, _shade: &Shade, _ctm: Matrix, _alpha: f32, _cp: ColorParams) {
        self.unsupported = true;
    }

    fn fill_image(&mut self, _img: &Image, _ctm: Matrix, _alpha: f32, _cp: ColorParams) {
        self.unsupported = true;
    }

    fn fill_image_mask(
        &mut self,
        _img: &Image,
        _ctm: Matrix,
        _cs: &Colorspace,
        _color: &[f32],
        _alpha: f32,
        _cp: ColorParams,
    ) {
        self.unsupported = true;
    }

    fn clip_image_mask(&mut self, _img: &Image, _ctm: Matrix, _scissor: Rect) {
        self.unsupported = true;
    }

    fn begin_mask(
        &mut self,
        _area: Rect,
        _luminosity: bool,
        _cs: &Colorspace,
        _color: &[f32],
        _cp: ColorParams,
    ) {
        self.unsupported = true;
    }

    fn begin_group(
        &mut self,
        _area: Rect,
        _cs: &Colorspace,
        _isolated: bool,
        _knockout: bool,
        _blendmode: BlendMode,
        _alpha: f32,
    ) {
        self.unsupported = true;
    }

    fn begin_tile(
        &mut self,
        _area: Rect,
        _view: Rect,
        _x_step: f32,
        _y_step: f32,
        _ctm: Matrix,
        _id: Option<NonZero<i32>>,
        _doc_id: Option<NonZero<i32>>,
    ) -> Option<NonZero<i32>> {
        self.unsupported = true;
        None
    }
}

struct TransformedCmdCollector {
    ctm: Matrix,
    cmds: Vec<Cmd>,
    overflow: bool,
}

impl TransformedCmdCollector {
    fn pt(&mut self, x: f32, y: f32) -> (f32, f32) {
        let tx = x * self.ctm.a + y * self.ctm.c + self.ctm.e;
        let ty = x * self.ctm.b + y * self.ctm.d + self.ctm.f;
        if !tx.is_finite() || !ty.is_finite() || tx.abs() > 16.0 || ty.abs() > 16.0 {
            self.overflow = true;
        }
        (tx, ty)
    }
}

impl PathWalker for TransformedCmdCollector {
    fn move_to(&mut self, x: f32, y: f32) {
        let (tx, ty) = self.pt(x, y);
        self.cmds.push(Cmd::Move(tx, ty));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (tx, ty) = self.pt(x, y);
        self.cmds.push(Cmd::Line(tx, ty));
    }
    fn curve_to(&mut self, cx1: f32, cy1: f32, cx2: f32, cy2: f32, ex: f32, ey: f32) {
        let (tcx1, tcy1) = self.pt(cx1, cy1);
        let (tcx2, tcy2) = self.pt(cx2, cy2);
        let (tex, tey) = self.pt(ex, ey);
        self.cmds
            .push(Cmd::Curve(tcx1, tcy1, tcx2, tcy2, tex, tey));
    }
    fn close(&mut self) {
        self.cmds.push(Cmd::Close);
    }
}

/// A [`PathWalker`] that copies a path into the command list the font builder
/// takes.
struct CmdCollector(Vec<Cmd>);

impl PathWalker for CmdCollector {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.push(Cmd::Move(x, y));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.push(Cmd::Line(x, y));
    }
    fn curve_to(&mut self, cx1: f32, cy1: f32, cx2: f32, cy2: f32, ex: f32, ey: f32) {
        self.0.push(Cmd::Curve(cx1, cy1, cx2, cy2, ex, ey));
    }
    fn close(&mut self) {
        self.0.push(Cmd::Close);
    }
}

/* ------------------------------------------------------------------ */
/* the collector device                                                */

/// The device the plan walks the document with: it draws nothing.
///
/// A glyph shown as a clip still counts, and leaving one out would leave its font
/// unknown, so every text callback is followed.
#[derive(Default)]
struct Collector {
    fonts: Vec<FontUse>,
    by_ptr: HashMap<usize, usize>,
    by_key: HashMap<String, usize>,
}

impl Collector {
    fn new() -> Self {
        Self {
            fonts: Vec::new(),
            by_ptr: HashMap::new(),
            by_key: HashMap::new(),
        }
    }

    fn note(&mut self, text: &Text) {
        for span in text.spans() {
            // `span.font()` hands over a kept handle, so the font outlives this
            // callback - which is what lets the walk draw its missing glyphs once
            // the page has been interpreted.
            let font = span.font();
            let ptr = crate::ffi::font_ptr(&font);
            let font_id = match self.by_ptr.get(&ptr) {
                Some(id) => *id,
                None => {
                    let key = crate::ffi::font_key(&font);
                    if let Some(&id) = self.by_key.get(&key) {
                        self.by_ptr.insert(ptr, id);
                        self.fonts[id].kept.push(font);
                        id
                    } else {
                        let id = self.fonts.len();
                        let buffer_id = crate::ffi::font_buffer_id(&font);
                        let name = font.name().to_string();
                        self.by_ptr.insert(ptr, id);
                        self.by_key.insert(key.clone(), id);
                        self.fonts.push(FontUse {
                            key,
                            buffer_id,
                            name,
                            font,
                            kept: Vec::new(),
                            gids: Vec::new(),
                            present: HashSet::new(),
                            codes: OrderedMap::new(),
                            ligature: OrderedMap::new(),
                        });
                        id
                    }
                }
            };
            for item in span.items() {
                let gid = item.gid();
                if gid < 0 {
                    continue;
                }
                let gid = gid as u32;
                let code = item.ucs();
                let use_ = &mut self.fonts[font_id];
                // A code that *is* a ligature character already says what the
                // glyph is written as, and no dictionary has to be asked.
                if (0xfb00..=0xfb06).contains(&code) {
                    if let Some(text) = ligature_letters(code as u32) {
                        use_.ligature.set(gid, text);
                    }
                }
                // The first code wins for a gid, as the outline writer's own
                // `data-text` did - and a glyph MuPDF could not name is left
                // without one, so the plan and the per-page fonts agree on which
                // glyphs have a character at all. That same lookup is what says
                // whether the gid has been seen: the same letter is drawn over
                // and over, and a page of a specification draws millions.
                let first = if usable_code(code) {
                    if use_.codes.contains_key(&gid) {
                        false
                    } else {
                        use_.codes.set(gid, code as u32);
                        true
                    }
                } else {
                    true
                };
                if first && use_.present.insert(gid) {
                    use_.gids.push(gid);
                }
            }
        }
    }
}

fn usable_code(code: i32) -> bool {
    code > 0 && code <= 0x10ffff && code != 0xfffd
}

impl NativeDevice for Collector {
    fn fill_text(
        &mut self,
        text: &Text,
        _ctm: Matrix,
        _cs: &Colorspace,
        _color: &[f32],
        _alpha: f32,
        _cp: ColorParams,
    ) {
        self.note(text);
    }
    fn stroke_text(
        &mut self,
        text: &Text,
        _stroke: &StrokeState,
        _ctm: Matrix,
        _cs: &Colorspace,
        _color: &[f32],
        _alpha: f32,
        _cp: ColorParams,
    ) {
        self.note(text);
    }
    fn clip_text(&mut self, text: &Text, _ctm: Matrix, _scissor: Rect) {
        self.note(text);
    }
    fn clip_stroke_text(
        &mut self,
        text: &Text,
        _stroke: &StrokeState,
        _ctm: Matrix,
        _scissor: Rect,
    ) {
        self.note(text);
    }
    fn ignore_text(&mut self, text: &Text, _ctm: Matrix) {
        self.note(text);
    }
    fn fill_image(&mut self, _img: &Image, _ctm: Matrix, _alpha: f32, _cp: ColorParams) {}
    fn fill_shade(&mut self, _shade: &Shade, _ctm: Matrix, _alpha: f32, _cp: ColorParams) {}
    fn begin_group(
        &mut self,
        _area: Rect,
        _cs: &Colorspace,
        _isolated: bool,
        _knockout: bool,
        _blendmode: BlendMode,
        _alpha: f32,
    ) {
    }
    fn end_group(&mut self) {}
    fn begin_mask(
        &mut self,
        _area: Rect,
        _luminosity: bool,
        _cs: &Colorspace,
        _color: &[f32],
        _cp: ColorParams,
    ) {
    }
    fn end_mask(&mut self, _f: &Function) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A code belongs to a glyph, not the other way round: two glyphs can be
    /// drawn for one code - the `f` of a word and the `fi` ligature a document
    /// writes as `f` - and each keeps a character a reader can type. The letter
    /// keeps its letter; a private-use code here would put a character that is
    /// not a letter into the page's text, and bionic reading counts a word's
    /// letters.
    #[test]
    fn a_letter_and_a_ligature_drawn_for_one_code_keep_their_own() {
        let f = b'f' as u32;
        let ligature = 0xfb01;
        let mut plan = Plan::new();
        let mut by_code: OrderedMap<(u32, u32), ()> = OrderedMap::new();
        by_code.set((f, 28), ());
        by_code.set((f, 49), ());
        let mut codes_by_gid = OrderedMap::new();
        codes_by_gid.set(28, vec![f]);
        codes_by_gid.set(49, vec![f]);
        let mut letters = OrderedMap::new();
        letters.set(49, "fi".to_string());
        plan.entries.push(Entry {
            key: "test".into(),
            name: "test".into(),
            outlines: HashMap::from([
                (28, Some(vec![Cmd::Move(0.0, 0.0), Cmd::Line(0.4, 0.7)])),
                (49, Some(vec![Cmd::Move(0.0, 0.0), Cmd::Line(0.9, 0.7)])),
            ]),
            unoutlineable: HashSet::new(),
            seen: HashSet::from([28, 49]),
            advances: HashMap::from([(28, 0.3f32), (49, 0.6f32)]),
            by_code,
            codes_by_gid,
            letters,
            code_of: HashMap::new(),
            blank: HashSet::new(),
            letters_of: HashMap::new(),
            face: None,
            signature: String::new(),
        });

        plan.compile(0);

        let entry = &plan.entries[0];
        assert_eq!(entry.code_of.get(&28), Some(&f), "the letter keeps its letter");
        assert_eq!(
            entry.code_of.get(&49),
            Some(&ligature),
            "the ligature keeps Unicode's character for it"
        );
        assert!(
            !entry.code_of.values().any(|code| (0xe000..=0xf8ff).contains(code)),
            "no glyph should fall back to a private-use code: {:?}",
            entry.code_of
        );
    }

    fn build_pdf(objects: Vec<Vec<u8>>) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = vec![0usize];
        for (i, obj) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(obj);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes(),
        );
        for offset in &offsets[1..] {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                offsets.len()
            )
            .as_bytes(),
        );
        pdf
    }

    fn stream_obj(dict_extra: &str, data: &[u8]) -> Vec<u8> {
        let mut out = format!("<< /Length {}{} >>\nstream\n", data.len(), dict_extra).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\nendstream");
        out
    }

    #[test]
    fn two_embedded_fonts_with_the_same_name_stay_separate() {
        fn tounicode_cmap(code: u32, ch: char) -> Vec<u8> {
            let body = format!(
                "/CIDInit /ProcSet findresource begin\n\
                 12 dict begin\n\
                 begincmap\n\
                 /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
                 /CMapName /Adobe-Identity-UCS def\n\
                 /CMapType 2 def\n\
                 1 begincodespacerange\n\
                 <0000> <FFFF>\n\
                 endcodespacerange\n\
                 1 beginbfchar\n\
                 <{code:04X}> <{:04X}>\n\
                 endbfchar\n\
                 endcmap\n\
                 CMapName currentdict /CMap defineresource pop\n\
                 end\n\
                 end\n",
                ch as u32
            );
            stream_obj("", body.as_bytes())
        }

        fn as_otto(mut sfnt: Vec<u8>) -> Vec<u8> {
            sfnt[..4].copy_from_slice(b"OTTO");
            sfnt
        }

        let font_a = as_otto(
            build_font(
                &[OutlineGlyph {
                    gid: 1,
                    cmds: vec![
                        Cmd::Move(0.1, 0.0),
                        Cmd::Line(0.6, 0.0),
                        Cmd::Line(0.6, 0.7),
                        Cmd::Line(0.1, 0.7),
                        Cmd::Close,
                    ],
                    codes: vec![b'A' as u32],
                    advance_em: Some(0.7),
                }],
                &[],
                "ABCDEF+TestFont",
                1000,
            )
            .expect("font A")
            .data,
        );
        let font_b = as_otto(
            build_font(
                &[OutlineGlyph {
                    gid: 1,
                    cmds: vec![
                        Cmd::Move(0.1, 0.0),
                        Cmd::Line(0.6, 0.0),
                        Cmd::Line(0.35, 0.7),
                        Cmd::Close,
                    ],
                    codes: vec![b'B' as u32],
                    advance_em: Some(0.7),
                }],
                &[],
                "ABCDEF+TestFont",
                1000,
            )
            .expect("font B")
            .data,
        );

        let content = b"BT /F1 18 Tf 20 100 Td <0001> Tj /F2 18 Tf 40 0 Td <0001> Tj ET";
        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 160] /Resources << /Font << /F1 5 0 R /F2 9 0 R >> >> /Contents 4 0 R >>".to_vec(),
            stream_obj("", content),
            // Font 1 (objects 5..8)
            b"<< /Type /Font /Subtype /Type0 /BaseFont /ABCDEF+TestFont /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 8 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /CIDFontType0 /BaseFont /ABCDEF+TestFont /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 7 0 R >>".to_vec(),
            b"<< /Type /FontDescriptor /FontName /ABCDEF+TestFont /Flags 4 /FontBBox [0 0 1000 1000] /ItalicAngle 0 /Ascent 800 /Descent -200 /CapHeight 700 /StemV 80 /FontFile3 13 0 R >>".to_vec(),
            tounicode_cmap(1, 'A'),
            // Font 2 (objects 9..12)
            b"<< /Type /Font /Subtype /Type0 /BaseFont /ABCDEF+TestFont /Encoding /Identity-H /DescendantFonts [10 0 R] /ToUnicode 12 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /CIDFontType0 /BaseFont /ABCDEF+TestFont /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 11 0 R >>".to_vec(),
            b"<< /Type /FontDescriptor /FontName /ABCDEF+TestFont /Flags 4 /FontBBox [0 0 1000 1000] /ItalicAngle 0 /Ascent 800 /Descent -200 /CapHeight 700 /StemV 80 /FontFile3 14 0 R >>".to_vec(),
            tounicode_cmap(1, 'B'),
            // Font streams (13, 14)
            stream_obj(" /Subtype /OpenType", &font_a),
            stream_obj(" /Subtype /OpenType", &font_b),
        ];

        let pdf = build_pdf(objects);
        let mut core = crate::Core::open(&pdf, "application/pdf").expect("open");
        core.plan_fonts().expect("plan");
        assert_eq!(core.faces().len(), 2, "two distinct font programs must yield two faces");

        let opts = crate::RenderOptions {
            embed_fonts: true,
            ..Default::default()
        };
        let rendered = core.render_page(0, &opts).expect("render");
        assert_eq!(rendered.stats.fonts, 2, "both faces used on page");
        assert_ne!(
            core.faces()[0].family,
            core.faces()[1].family,
            "families must be distinct"
        );
        assert!(rendered.svg.contains(&core.faces()[0].family));
        assert!(rendered.svg.contains(&core.faces()[1].family));
        assert!(rendered.svg.contains("A</tspan>"), "svg missing A: {}", rendered.svg);
        assert!(rendered.svg.contains("B</tspan>"), "svg missing B: {}", rendered.svg);

        let saved = core.save().expect("save");
        let mut reopened = crate::Core::open(&saved, "application/pdf").expect("reopen");
        reopened.plan_fonts().expect("replan");
        let re_rendered = reopened.render_page(0, &opts).expect("rerender");
        assert_eq!(re_rendered.svg, rendered.svg, "save/reopen must be deterministic");
    }

    #[test]
    fn type3_vector_font_plans_and_renders_text_and_fallback() {
        let tounicode = stream_obj(
            "",
            b"/CIDInit /ProcSet findresource begin\n\
              12 dict begin\n\
              begincmap\n\
              /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
              /CMapName /Adobe-Identity-UCS def\n\
              /CMapType 2 def\n\
              1 begincodespacerange\n\
              <00> <FF>\n\
              endcodespacerange\n\
              2 beginbfchar\n\
              <41> <0041>\n\
              <42> <0020>\n\
              endbfchar\n\
              endcmap\n\
              CMapName currentdict /CMap defineresource pop\n\
              end\n\
              end\n",
        );
        let content = b"BT /F1 18 Tf 20 100 Td <4142> Tj ET";
        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 160] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
            stream_obj("", content),
            b"<< /Type /Font /Subtype /Type3 /BaseFont /TestType3 /Name /TestType3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] /FirstChar 65 /LastChar 66 /Widths [684 318] /Encoding << /Type /Encoding /Differences [65 /A /space] >> /CharProcs << /A 6 0 R /space 7 0 R >> /ToUnicode 8 0 R >>".to_vec(),
            stream_obj("", b"684 0 0 0 600 700 d1\n100 0 m 500 0 l 300 700 l h f"),
            stream_obj("", b"318 0 0 0 0 0 d1\nf"),
            tounicode,
        ];

        let pdf = build_pdf(objects);
        let mut core = crate::Core::open(&pdf, "application/pdf").expect("open");
        let opts = crate::RenderOptions {
            embed_fonts: true,
            ..Default::default()
        };

        // Before plan_fonts(), Type 3 glyph must still render visibly via fallback replay.
        let un_planned = core.render_page(0, &opts).expect("unplanned render");
        assert!(
            un_planned.svg.contains("<path "),
            "fallback render must emit path for Type 3 glyph: {}",
            un_planned.svg
        );

        core.plan_fonts().expect("plan");
        assert_eq!(core.faces().len(), 1, "Type 3 font must build one face");
        let compiled = core.plan_for_probe().compiled_faces();
        assert_eq!(compiled.len(), 1);
        let a_glyph = compiled[0]
            .glyphs
            .iter()
            .find(|(_, codes, _, _)| codes.contains(&(b'A' as u32)))
            .expect("compiled face must contain glyph for 'A'");
        assert!(
            !a_glyph.2.is_empty(),
            "Type 3 glyph 'A' must have non-empty em-unit outline"
        );
        match a_glyph.2[0] {
            Cmd::Move(x, y) => {
                assert!((x - 0.1).abs() < 1e-4 && y.abs() < 1e-4, "got ({x}, {y})");
            }
            other => panic!("unexpected first cmd: {other:?}"),
        }

        let rendered = core.render_page(0, &opts).expect("planned render");
        assert_eq!(rendered.stats.fonts, 1);
        assert!(rendered.stats.as_text >= 1);
        assert!(rendered.svg.contains(&core.faces()[0].family));
        assert!(
            rendered.svg.contains(">A </tspan>"),
            "svg missing A: {}",
            rendered.svg
        );

        let saved = core.save().expect("save");
        let mut reopened = crate::Core::open(&saved, "application/pdf").expect("reopen");
        reopened.plan_fonts().expect("replan");
        let re_rendered = reopened.render_page(0, &opts).expect("rerender");
        assert_eq!(
            re_rendered.svg, rendered.svg,
            "save/reopen must be deterministic"
        );
    }

    #[test]
    fn two_type3_fonts_with_same_base_name_stay_separate() {
        let content = b"BT /F1 18 Tf 20 100 Td <41> Tj /F2 18 Tf 40 0 Td <41> Tj ET";
        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 160] /Resources << /Font << /F1 5 0 R /F2 7 0 R >> >> /Contents 4 0 R >>".to_vec(),
            stream_obj("", content),
            b"<< /Type /Font /Subtype /Type3 /BaseFont /BMQQDV+DejaVuSans /Name /BMQQDV+DejaVuSans /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] /FirstChar 65 /LastChar 65 /Widths [600] /Encoding << /Type /Encoding /Differences [65 /A] >> /CharProcs << /A 6 0 R >> >>".to_vec(),
            stream_obj("", b"600 0 0 0 600 700 d1\n100 0 m 500 0 l 300 700 l h f"),
            b"<< /Type /Font /Subtype /Type3 /BaseFont /BMQQDV+DejaVuSans /Name /BMQQDV+DejaVuSans /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] /FirstChar 65 /LastChar 65 /Widths [600] /Encoding << /Type /Encoding /Differences [65 /A] >> /CharProcs << /A 8 0 R >> >>".to_vec(),
            stream_obj("", b"600 0 0 0 600 700 d1\n100 0 400 700 re f"),
        ];

        let pdf = build_pdf(objects);
        let mut core = crate::Core::open(&pdf, "application/pdf").expect("open");
        core.plan_fonts().expect("plan");
        assert_eq!(
            core.faces().len(),
            2,
            "two distinct Type 3 fonts sharing a BaseFont must yield two faces"
        );
        assert_ne!(core.faces()[0].family, core.faces()[1].family);
        let compiled = core.plan_for_probe().compiled_faces();
        assert_eq!(compiled.len(), 2);
        assert_ne!(compiled[0].glyphs[0].2, compiled[1].glyphs[0].2);
    }

    #[test]
    fn type3_non_outlineable_colored_and_bitmap_glyphs_replay_faithfully() {
        let mut img_proc = b"600 0 0 0 600 700 d1\n600 0 0 600 0 0 cm\nBI\n/IM true\n/W 2\n/H 2\n/BPC 1\n/D [1 0]\nID ".to_vec();
        img_proc.extend_from_slice(b"\x80\x40\nEI");
        let content = b"BT /F1 18 Tf 20 100 Td <41> Tj 0 0 1 rg 40 0 Td <42> Tj ET";
        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 160] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
            stream_obj("", content),
            b"<< /Type /Font /Subtype /Type3 /BaseFont /MixedType3 /Name /MixedType3 /FontMatrix [0.001 0 0 0.001 0 0] /FontBBox [0 0 1000 1000] /FirstChar 65 /LastChar 66 /Widths [600 600] /Encoding << /Type /Encoding /Differences [65 /A /B] >> /CharProcs << /A 6 0 R /B 7 0 R >> >>".to_vec(),
            stream_obj("", b"600 0 d0\n1 0 0 rg\n100 0 400 700 re f"),
            stream_obj("", &img_proc),
        ];

        let pdf = build_pdf(objects);
        let mut core = crate::Core::open(&pdf, "application/pdf").expect("open");
        core.plan_fonts().expect("plan");
        assert_eq!(
            core.faces().len(),
            0,
            "non-outlineable Type 3 glyphs must not build empty WOFF faces"
        );

        let opts = crate::RenderOptions {
            embed_fonts: true,
            ..Default::default()
        };
        let rendered = core.render_page(0, &opts).expect("render");
        assert!(
            rendered.svg.contains("fill=\"#ff0000\""),
            "colored d0 Type 3 glyph must keep its red fill: {}",
            rendered.svg
        );
        assert!(
            rendered.svg.contains("<mask ")
                && rendered.svg.contains("<image ")
                && rendered.svg.contains("fill=\"#0000ff\""),
            "uncolored d1 bitmap Type 3 glyph must render mask+image with caller's blue fill: {}",
            rendered.svg
        );
    }
}

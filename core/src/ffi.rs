//! The raw MuPDF calls the safe binding does not reach.
//!
//! `mupdf` 0.8 covers the device protocol and little beyond it. `Shade` is a
//! handle with a `Drop` and no accessors at all; `Pixmap`, `Image`, `Function`
//! and `Context` keep their pointer private; and there is no binding for
//! `fz_convert_color`, `fz_eval_function` or `fz_bound_shade`. What a shading
//! *is* - its family, its two circles, its colour ramp, its own matrix - and what
//! a soft mask's transfer function does are exactly those pieces, so this module
//! reads the pointer out of the handle and asks MuPDF directly. It also holds the
//! image encoder, because the one MuPDF's own SVG device uses is not re-exported
//! either and writing another would be a second opinion about every photograph.
//!
//! Every handle read here is a newtype over a single non-null pointer - an
//! `Image` carries a `PhantomData` beside its pointer, which takes no space - so
//! the field sits at offset zero and the handle's bytes *are* the pointer. The
//! size and alignment assertions in the macro below fail the build if one of
//! them ever stops being one pointer wide, which is the whole of what those reads
//! rest on. Nothing here takes ownership: the handles stay MuPDF's and are
//! dropped by their owners in `mupdf`, never by this module.
//!
//! `fz_shade`'s own documentation says "do not access the members directly".
//! There is no other way to reach them from Rust, and the alternative is to leave
//! every shading and every soft mask unrendered, so the members are read - but
//! only in this file, and only through the accessors below.

use std::ptr::{self, NonNull};
use std::slice;

use mupdf::{ColorParams, Context, DisplayList, Font, Function, Image, Matrix, Path, Rect, Shade};

use mupdf_sys as sys;

/// Read the pointer out of a one-field handle.
macro_rules! handle_pointer {
    ($(#[$meta:meta])* $name:ident, $handle:ty, $raw:ty) => {
        const _: () = {
            assert!(std::mem::size_of::<$handle>() == std::mem::size_of::<$raw>());
            assert!(std::mem::align_of::<$handle>() == std::mem::align_of::<$raw>());
        };

        $(#[$meta])*
        fn $name(handle: &$handle) -> $raw {
            // SAFETY: `$handle` is exactly one pointer wide and aligned, checked
            // by the assertions above, so this reads that one pointer and no
            // other byte of the handle. The handle is alive for the length of
            // the borrow, and the pointer it holds is either null or one MuPDF
            // owns for at least as long.
            unsafe { *(handle as *const $handle).cast::<$raw>() }
        }
    };
}

handle_pointer!(
    /// The `fz_context` the `mupdf` crate is itself using.
    ///
    /// The crate's own context, not a second one: a colour converted here and a
    /// pixmap allocated there belong to the same context, which is the only way
    /// the two can be mixed safely.
    context,
    Context,
    *mut sys::fz_context
);

handle_pointer!(
    /// The `fz_shade` behind a `Shade`.
    shade_pointer,
    Shade,
    *mut sys::fz_shade
);

handle_pointer!(
    /// The `fz_function` behind a `Function`.
    function_pointer,
    Function,
    *mut sys::fz_function
);

handle_pointer!(
    /// The `fz_image` behind an `Image`.
    image_pointer,
    Image,
    *mut sys::fz_image
);

handle_pointer!(
    /// The `fz_path` behind a `Path`.
    path_pointer,
    Path,
    *mut sys::fz_path
);

handle_pointer!(
    /// The `fz_font` behind a `Font`.
    font_pointer,
    Font,
    *mut sys::fz_font
);

const _: () = {
    assert!(std::mem::size_of::<DisplayList>() == std::mem::size_of::<*mut sys::fz_display_list>());
    assert!(
        std::mem::align_of::<DisplayList>() == std::mem::align_of::<*mut sys::fz_display_list>()
    );
};

/// A prepared Type 3 glyph's display list, font matrix, and MuPDF `t3flags`.
pub struct T3Glyph {
    pub list: DisplayList,
    pub matrix: Matrix,
    pub flags: u16,
}

impl T3Glyph {
    /// True when the Type 3 glyph (`d1`) inherits the caller's fill colour rather than
    /// painting its own colours (`d0`).
    pub fn is_uncolored(&self) -> bool {
        let f = self.flags as u32;
        (f & sys::FZ_DEVFLAG_COLOR) == 0
            && ((f & sys::FZ_DEVFLAG_MASK) != 0
                || (f & sys::FZ_DEVFLAG_FILLCOLOR_UNDEFINED) != 0)
    }
}

/// Result of looking up a Type 3 glyph on a live `Font` handle.
pub enum T3GlyphLookup {
    /// Not a Type 3 font, `gid` is out of range, or the font has no proc for `gid`.
    Missing,
    /// `t3procs[gid]` exists, but its display list is null (e.g. a blank space glyph).
    Empty,
    /// Prepared Type 3 glyph display list ready to replay.
    Glyph(T3Glyph),
}

/// True when `font` is a PDF Type 3 font (`t3procs` is populated).
pub fn is_type3(font: &Font) -> bool {
    let raw = font_pointer(font);
    !raw.is_null() && !unsafe { (*raw).t3procs }.is_null()
}

/// Look up a Type 3 glyph's prepared display list, font matrix, and flags.
pub fn t3_glyph(font: &Font, gid: i32) -> T3GlyphLookup {
    let raw = font_pointer(font);
    if raw.is_null() || gid < 0 {
        return T3GlyphLookup::Missing;
    }
    let t3procs = unsafe { (*raw).t3procs };
    if t3procs.is_null() {
        return T3GlyphLookup::Missing;
    }
    let count = unsafe { (*raw).glyph_count }.clamp(0, 256);
    if gid >= count {
        return T3GlyphLookup::Missing;
    }
    let idx = gid as usize;
    let proc_buf = unsafe { *t3procs.add(idx) };
    if proc_buf.is_null() {
        return T3GlyphLookup::Missing;
    }
    let t3lists = unsafe { (*raw).t3lists };
    let list = if t3lists.is_null() {
        ptr::null_mut()
    } else {
        unsafe { *t3lists.add(idx) }
    };
    if list.is_null() {
        return T3GlyphLookup::Empty;
    }
    let kept = unsafe { sys::fz_keep_display_list(ctx(), list) };
    let Some(nn) = NonNull::new(kept) else {
        return T3GlyphLookup::Empty;
    };
    // SAFETY: `DisplayList` is a transparent single-field wrapper around `NonNull<fz_display_list>`
    // whose `Drop` calls `fz_drop_display_list` on the refcount incremented by `fz_keep_display_list`.
    let display_list: DisplayList = unsafe { std::mem::transmute(nn) };
    let m = unsafe { (*raw).t3matrix };
    let flags = unsafe {
        let tf = (*raw).t3flags;
        if tf.is_null() {
            0
        } else {
            *tf.add(idx)
        }
    };
    T3GlyphLookup::Glyph(T3Glyph {
        list: display_list,
        matrix: Matrix::new(m.a, m.b, m.c, m.d, m.e, m.f),
        flags,
    })
}

/// Raw `fz_font` pointer address for ephemeral per-page memoization while the `Font` handle stays pinned.
pub fn font_ptr(font: &Font) -> usize {
    font_pointer(font) as usize
}

/// Borrow the raw font program buffer attached to an `fz_font`, if any.
unsafe fn buffer_bytes<'a>(raw: *mut sys::fz_font) -> Option<&'a [u8]> {
    if raw.is_null() {
        return None;
    }
    let buf = unsafe { (*raw).buffer };
    if buf.is_null() {
        return None;
    }
    let mut data: *mut u8 = ptr::null_mut();
    let len = unsafe { sys::fz_buffer_storage(ctx(), buf, &mut data) };
    if data.is_null() || len == 0 {
        None
    } else {
        Some(unsafe { slice::from_raw_parts(data, len) })
    }
}

/// Content-addressed digest of a font's underlying buffer, if present.
pub fn font_buffer_id(font: &Font) -> Option<String> {
    let raw = font_pointer(font);
    unsafe { buffer_bytes(raw) }.map(crate::util::buffer_digest)
}

/// Deterministic identity key distinguishing distinct font programs, subfonts, style flags, and substitute widths.
pub fn font_key(font: &Font) -> String {
    let raw = font_pointer(font);
    if raw.is_null() {
        return format!("named\u{0}{}", font.name());
    }
    let (flags, subfont, buf_id) = unsafe {
        let flags = (*raw).flags;
        let subfont = (*raw).subfont;
        let buf_id = buffer_bytes(raw).map(crate::util::buffer_digest);
        (flags, subfont, buf_id)
    };
    let is_substitute = flags.ft_substitute() != 0;
    let fake_bold = flags.fake_bold() != 0;
    let fake_italic = flags.fake_italic() != 0;
    let ft_stretch = flags.ft_stretch() != 0;
    let style_bits: u32 =
        (fake_bold as u32) | ((fake_italic as u32) << 1) | ((ft_stretch as u32) << 2);

    if !is_substitute {
        if let Some(id) = buf_id {
            return format!("buf|{subfont}|{style_bits}|{id}");
        }
        let t3procs = unsafe { (*raw).t3procs };
        if !t3procs.is_null() {
            let mut digest = crate::util::Digest::new();
            let m = unsafe { (*raw).t3matrix };
            for v in [m.a, m.b, m.c, m.d, m.e, m.f] {
                digest.f32(v);
            }
            digest.end_field();
            let count = unsafe { (*raw).glyph_count }.clamp(0, 256) as usize;
            let t3widths = unsafe { (*raw).t3widths };
            for gid in 0..count {
                let buf = unsafe { *t3procs.add(gid) };
                if buf.is_null() {
                    continue;
                }
                digest.u32(gid as u32);
                let mut data: *mut u8 = ptr::null_mut();
                let len = unsafe { sys::fz_buffer_storage(ctx(), buf, &mut data) };
                if !data.is_null() && len > 0 {
                    let bytes = unsafe { slice::from_raw_parts(data, len) };
                    digest.bytes(bytes);
                }
                if !t3widths.is_null() {
                    digest.f32(unsafe { *t3widths.add(gid) });
                }
                digest.end_field();
            }
            return format!("t3|{style_bits}|{}", digest.name());
        }
        return format!("named\u{0}{}", font.name());
    }

    let width_sig = unsafe {
        if ft_stretch && !(*raw).width_table.is_null() && (*raw).width_count > 0 {
            let mut digest = crate::util::Digest::new();
            digest.u32((*raw).width_default as i32 as u32);
            let table = slice::from_raw_parts((*raw).width_table, (*raw).width_count as usize);
            for &w in table {
                digest.u32(w as i32 as u32);
            }
            digest.name()
        } else {
            String::new()
        }
    };
    format!(
        "sub|{}|{subfont}|{style_bits}|{}|{width_sig}",
        font.name(),
        buf_id.as_deref().unwrap_or("")
    )
}

/// The box a path occupies under a transform, with no stroke widening it.
///
/// `fz_bound_path` is the exact bound - it walks the curves rather than the
/// control points - and passing a null stroke is the whole reason this is here
/// rather than a call to the safe wrapper: `Path::bounds` insists on a
/// `StrokeState`, and MuPDF turns a zero-width stroke into half a unit of
/// expansion (`adjust_rect_for_stroke`), so a *fill* measured through the safe
/// wrapper comes out up to a point wider than the fill. The crop rules compare
/// these boxes to the page and to each other, so a point of slack is a title
/// kept that should have been trimmed. A null stroke is the answer MuPDF's own
/// SVG device gives for a fill, and it is the answer here.
pub fn bound_path(path: &Path, ctm: &Matrix) -> Rect {
    let path = path_pointer(path);
    // SAFETY: the handle is live for the length of the borrow and `fz_bound_path`
    // neither takes ownership of it nor throws - it walks the path, which is what
    // the safe wrapper does too.
    let r = unsafe { sys::fz_bound_path(ctx(), path, ptr::null(), ctm.clone().into()) };
    Rect::new(r.x0, r.y0, r.x1, r.y1)
}

/// An image as the `data:` URI MuPDF's own SVG device would have written.
///
/// This is `fz_append_image_as_data_uri` itself rather than an encoder of our
/// own, and it is what makes an image here byte for byte the image MuPDF's SVG
/// writer would have emitted: a JPEG in grey or sRGB is passed through as it
/// stands - its EXIF orientation rewritten to none on the way, so a browser does
/// not rotate an image MuPDF has already rotated - a PNG is passed through, and
/// anything else is re-encoded, lossily for a lossy source. Re-encoding every
/// image as PNG instead costs more than an order of magnitude on a photograph.
///
/// A soft mask is not part of this: an image's mask arrives as a clip or a mask
/// of its own around the fill, never inside the colour data.
pub fn image_data_uri(image: &Image) -> Option<String> {
    let ctx = ctx();
    let buf = unsafe { sys::fz_new_buffer(ctx, 4096) };
    if buf.is_null() {
        return None;
    }
    let mut data: *mut u8 = ptr::null_mut();
    // SAFETY: both handles are live for the length of the call, and the buffer
    // is one MuPDF made. A malformed image makes this raise, which lands in the
    // `fz_try` of the device wrapper that called us - the buffer then leaks, one
    // per unreadable image, which is the price of not having a Rust `fz_try`.
    let len = unsafe {
        sys::fz_append_image_as_data_uri(ctx, buf, image_pointer(image));
        sys::fz_buffer_storage(ctx, buf, &mut data)
    };
    // SAFETY: `fz_buffer_storage` hands back the buffer's own bytes and how many
    // of them there are; the buffer lives until the drop below.
    let uri = if data.is_null() || len == 0 {
        None
    } else {
        let bytes = unsafe { slice::from_raw_parts(data, len) };
        let mut uri = String::from_utf8_lossy(bytes).into_owned();
        // The writer wraps the base64 payload every 72 characters. A newline
        // inside an XML attribute is a newline only until the parser normalises
        // it into a space, so the breaks are taken out here rather than left to
        // the parser's discretion - base64 does not care either way.
        uri.retain(|c| !c.is_ascii_whitespace());
        Some(uri)
    };
    unsafe { sys::fz_drop_buffer(ctx, buf) };
    uri
}

/// The context, for the calls below that need one.
fn ctx() -> *mut sys::fz_context {
    context(&Context::get())
}

/// The four shading families MuPDF's `type` field distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// PDF shading type 1: a colour lattice over two parameters. It is a picture
    /// rather than a ramp, and no SVG gradient can express it.
    Function,
    /// PDF shading type 2: an axial (linear) shading between two points.
    Axial,
    /// PDF shading type 3: a radial shading between two circles.
    Radial,
    /// PDF shading types 4 to 7: a Gouraud or lattice mesh.
    Mesh,
}

/// The two circles of an axial or radial shading, `(x, y, r)` each.
#[derive(Debug, Clone, Copy)]
pub struct Circles {
    pub start: [f32; 3],
    pub end: [f32; 3],
    /// Whether the shading continues past each end, padded with that end's
    /// colour. False means it stops there, and nothing is painted beyond - which
    /// SVG can only say with a stop that fades to nothing.
    pub extend: [bool; 2],
}

/// Which family a shading belongs to.
pub fn kind(shade: &Shade) -> Kind {
    let shade = shade_pointer(shade);
    // MuPDF's `type` is a plain int; the constants are an unsigned enum.
    match unsafe { (*shade).type_ as u32 } {
        sys::FZ_LINEAR => Kind::Axial,
        sys::FZ_RADIAL => Kind::Radial,
        sys::FZ_FUNCTION_BASED => Kind::Function,
        _ => Kind::Mesh,
    }
}

/// The two circles of an axial or radial shading.
pub fn circles(shade: &Shade) -> Circles {
    let shade = shade_pointer(shade);
    // SAFETY: `type` says this is one of the two families that carry `l_or_r`.
    let circles = unsafe { (*shade).u.l_or_r };
    Circles {
        start: circles.coords[0],
        end: circles.coords[1],
        extend: [circles.extend[0] != 0, circles.extend[1] != 0],
    }
}

/// The matrix from the shading's own space to the space the `ctm` maps from.
pub fn matrix(shade: &Shade) -> Matrix {
    let shade = shade_pointer(shade);
    let m = unsafe { (*shade).matrix };
    Matrix::new(m.a, m.b, m.c, m.d, m.e, m.f)
}

/// The shading's bound under a transform, through MuPDF's own `fz_bound_shade`.
///
/// Every family is bounded differently - a radial by its circles, a mesh by two
/// corners, a function-based shading by its lattice - and MuPDF already knows
/// how, so the answer is asked for rather than guessed at.
pub fn bound(shade: &Shade, ctm: &Matrix) -> Rect {
    let shade = shade_pointer(shade);
    let r = unsafe { sys::fz_bound_shade(ctx(), shade, ctm.clone().into()) };
    Rect::new(r.x0, r.y0, r.x1, r.y1)
}

/// Whether a bound is one of MuPDF's infinities: a shading told to extend has no
/// edge in that direction.
pub fn is_infinite(rect: Rect) -> bool {
    rect.x0 <= -2.0e9 || rect.y0 <= -2.0e9 || rect.x1 >= 2.0e9 || rect.y1 >= 2.0e9
}

/// The colour a shading paints under itself before its ramp, when it has one.
pub fn background(shade: &Shade, cp: ColorParams) -> Option<[f32; 3]> {
    let shade = shade_pointer(shade);
    if unsafe { (*shade).use_background } == 0 {
        return None;
    }
    let cs = unsafe { (*shade).colorspace };
    let n = colorspace_components(cs)?;
    // SAFETY: `background` holds `FZ_MAX_COLORS` floats, and a colorspace with
    // `n` components never has `n` above that.
    let color = unsafe { &(&(*shade).background)[..n] };
    Some(to_rgb(cs, color, cp))
}

/// The number of colour components a shading's colours are given in, if it has a
/// colourspace at all. A shading without one is a mask, not a picture.
pub fn components(shade: &Shade) -> Option<usize> {
    let shade = shade_pointer(shade);
    colorspace_components(unsafe { (*shade).colorspace })
}

/// The shading's colour ramp, sampled where MuPDF samples it.
///
/// `fz_shade.function` is a table of 256 samples across the shading's parameter,
/// one row of `function_stride` components per sample, already in the shading's
/// colourspace - so this is PDF's own definition of the ramp rather than an
/// interpolation of our own. `None` when the shading carries no table, which is
/// a shading that is one flat colour or none at all.
pub fn ramp(shade: &Shade, cp: ColorParams) -> Option<Vec<[f32; 3]>> {
    let shade = shade_pointer(shade);
    let stride = unsafe { (*shade).function_stride };
    let table = unsafe { (*shade).function };
    let cs = unsafe { (*shade).colorspace };
    if stride <= 0 || table.is_null() || cs.is_null() {
        return None;
    }
    let n = stride as usize;
    let samples = 256;
    let mut out = Vec::with_capacity(samples);
    for i in 0..samples {
        // SAFETY: MuPDF's contract is that `function` points at `256 *
        // function_stride` floats, so row `i` is inside the allocation.
        let row = unsafe { slice::from_raw_parts(table.add(i * n), n) };
        out.push(to_rgb(cs, row, cp));
    }
    Some(out)
}

/// Whether MuPDF handed over a transfer function at all.
///
/// The `end_mask` shim in `mupdf` builds a `Function` around a pointer that is
/// null whenever the page has no transfer function, so the null test has to be
/// made on the pointer itself.
pub fn has_function(function: &Function) -> bool {
    !function_pointer(function).is_null()
}

/// One sample of a mask's transfer function.
pub fn transfer(function: &Function, t: f32) -> f32 {
    let function = function_pointer(function);
    if function.is_null() {
        return t;
    }
    let mut out = 0.0f32;
    // SAFETY: `function` is non-null and MuPDF's own evaluation, so the input
    // and output lengths are ours to choose; the function takes one input here
    // because a mask transfer function is one-dimensional.
    unsafe { sys::fz_eval_function(ctx(), function, &t, 1, &mut out, 1) };
    out
}

/// A colour in one colourspace as sRGB, through MuPDF's own conversion.
///
/// The same route `Colorspace::convert_color` takes, for a colourspace that
/// arrives as a raw pointer because it belongs to a shading rather than to a
/// device callback.
fn to_rgb(cs: *mut sys::fz_colorspace, color: &[f32], cp: ColorParams) -> [f32; 3] {
    if cs.is_null() {
        return [0.0, 0.0, 0.0];
    }
    let ctx = ctx();
    let mut out = [0.0f32; 3];
    // SAFETY: `cs` is a live colourspace owned by the shading, `color` holds at
    // least as many components as it has, `out` holds the three that device RGB
    // has, and the intermediate colourspace is deliberately none.
    unsafe {
        sys::fz_convert_color(
            ctx,
            cs,
            color.as_ptr(),
            sys::fz_device_rgb(ctx),
            out.as_mut_ptr(),
            ptr::null_mut(),
            cp.into(),
        );
    }
    out
}

/// How many colour components a colourspace has, or none when there is not one.
fn colorspace_components(cs: *mut sys::fz_colorspace) -> Option<usize> {
    if cs.is_null() {
        return None;
    }
    Some(unsafe { sys::fz_colorspace_n(ctx(), cs) } as usize)
}

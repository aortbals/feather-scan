//! Reads back PDFs written by `write_pdf`, to reprocess them and to check a new
//! file before it replaces anything. Deliberately strict: a file that another
//! app has edited is refused, because rewriting it would drop those edits.

use miniz_oxide::inflate::decompress_to_vec_zlib;

use crate::imaging::PageGeometry;

pub struct ReadPage {
    pub jpeg: Vec<u8>,
    pub geometry: PageGeometry,
    /// The page is shown rotated by 180°.
    pub upside_down: bool,
    pub has_text: bool,
}

pub struct ReadPdf {
    pub title: Option<String>,
    pub created: Option<String>,
    pub pages: Vec<ReadPage>,
}

/// Objects before the first page, and objects per page, in `write_pdf`.
const SHARED: usize = 9;
const PER_PAGE: usize = 3;
const INFO: usize = 3;

struct Obj<'a> {
    dict: &'a str,
    stream: &'a [u8],
}

pub fn read_pdf(data: &[u8]) -> Option<ReadPdf> {
    let objs = objects(data)?;
    let info = objs.get(INFO - 1)?.dict;
    if !info.contains("/Producer (Feather Scan)") {
        return None;
    }
    let body = objs.len().checked_sub(SHARED)?;
    if body == 0 || body % PER_PAGE != 0 {
        return None;
    }
    Some(ReadPdf {
        title: between(info, "/Title <FEFF", ">").and_then(utf16_from_hex),
        created: between(info, "/CreationDate (", ")").map(str::to_string),
        pages: objs[SHARED..]
            .chunks(PER_PAGE)
            .map(page)
            .collect::<Option<_>>()?,
    })
}

/// Every object in order, exactly as `serialize` lays them out, with nothing after.
fn objects(data: &[u8]) -> Option<Vec<Obj<'_>>> {
    let mut rest = data.strip_prefix(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n")?;
    let mut out = Vec::new();
    while !rest.starts_with(b"xref\n") {
        rest = rest.strip_prefix(format!("{} 0 obj\n", out.len() + 1).as_bytes())?;
        let end = rest.iter().position(|&b| b == b'\n')?;
        let dict = std::str::from_utf8(&rest[..end]).ok()?;
        rest = &rest[end..];
        let mut stream: &[u8] = &[];
        if let Some(r) = rest.strip_prefix(b"\nstream\n") {
            let len: usize = between(dict, "/Length ", " ")?.parse().ok()?;
            stream = r.get(..len)?;
            rest = r[len..].strip_prefix(b"\nendstream")?;
        }
        rest = rest.strip_prefix(b"\nendobj\n")?;
        out.push(Obj { dict, stream });
    }
    // An edit appended by another app would add a second end marker.
    let tail = std::str::from_utf8(rest).ok()?;
    (tail.ends_with("%%EOF\n") && tail.matches("%%EOF").count() == 1).then_some(out)
}

fn page(o: &[Obj]) -> Option<ReadPage> {
    let [page, content, image] = o else {
        return None;
    };
    if !page.dict.contains("/Type /Page ") || !image.dict.contains("/Filter /DCTDecode") {
        return None;
    }
    let num = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite());
    let media = between(page.dict, "/MediaBox [0 0 ", "]")?;
    let (page_w, page_h) = media.split_once(' ')?;
    let (page_w, page_h) = (num(page_w)?, num(page_h)?);
    let img_w = num(between(image.dict, "/Width ", " ")?)?;
    let img_h = num(between(image.dict, "/Height ", " ")?)?;

    let cs = decompress_to_vec_zlib(content.stream).ok()?;
    let cs = String::from_utf8(cs).ok()?;
    let m: Vec<f64> = between(&cs, "q ", " cm /Im0 Do Q")?
        .split(' ')
        .map(num)
        .collect::<Option<_>>()?;
    let [a, b, c, d, e, f] = m[..] else {
        return None;
    };

    // Undo `PageTransform`: the matrix maps the unit square to the page.
    let scale = a.hypot(b) / img_w;
    let det = a * d - b * c;
    if scale <= 0.0 || det.abs() < 1e-6 {
        return None;
    }
    let mut dpi = 72.0 / scale;
    if (dpi - dpi.round()).abs() < 0.05 {
        dpi = dpi.round();
    }
    // Skew is small, so a page turned by more than 90° was flipped.
    let upside_down = a < 0.0;
    let sign = if upside_down { -1.0 } else { 1.0 };
    let (x, y) = (page_w / 2.0 - e, page_h / 2.0 - f);
    let (u, v) = ((x * d - y * c) / det, (y * a - x * b) / det);
    Some(ReadPage {
        jpeg: image.stream.to_vec(),
        geometry: PageGeometry {
            cx: u * img_w,
            cy: (1.0 - v) * img_h,
            paper_w: page_w * dpi / 72.0,
            paper_h: page_h * dpi / 72.0,
            skew: (-b * sign).atan2(a * sign),
            detected: true,
            ..PageGeometry::full(img_w, img_h, dpi)
        },
        upside_down,
        has_text: cs.contains(" Tj"),
    })
}

fn between<'a>(s: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let i = s.find(start)? + start.len();
    let rest = &s[i..];
    Some(&rest[..rest.find(end)?])
}

fn utf16_from_hex(h: &str) -> Option<String> {
    let units: Vec<u16> = h
        .as_bytes()
        .chunks(4)
        .map(|c| u16::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok())
        .collect::<Option<_>>()?;
    String::from_utf16(&units).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::{OcrPage, Word};
    use crate::pdf::{Metadata, PdfPage, write_pdf};

    fn sample(upside_down: bool) -> (Vec<u8>, PageGeometry) {
        let g = PageGeometry {
            skew: 0.02,
            cx: 1290.0,
            cy: 1750.0,
            paper_w: 2550.0,
            paper_h: 3300.0,
            detected: true,
            ..PageGeometry::full(2608.0, 3512.0, 300.0)
        };
        let word = Word {
            text: "hi".into(),
            x: 0.1,
            y: 0.1,
            w: 0.1,
            h: 0.02,
        };
        let page = |lines| PdfPage {
            // Bytes that look like PDF structure must not confuse the reader.
            jpeg: b"\nendstream\nendobj\n%%EOF\n".to_vec(),
            geometry: g,
            ocr: OcrPage {
                lines,
                upside_down,
                ..Default::default()
            },
        };
        let pdf = write_pdf(
            &[page(vec![vec![word]]), page(vec![])],
            &Metadata {
                title: Some("Zoë – bill".into()),
                created: "D:20261224085518-08'00'".into(),
            },
        );
        (pdf, g)
    }

    #[test]
    fn reads_back_what_was_written() {
        for upside_down in [false, true] {
            let (pdf, g) = sample(upside_down);
            let r = read_pdf(&pdf).unwrap();
            assert_eq!(r.title.as_deref(), Some("Zoë – bill"));
            assert_eq!(r.created.as_deref(), Some("D:20261224085518-08'00'"));
            assert_eq!(r.pages.len(), 2);
            assert!(r.pages[0].has_text && !r.pages[1].has_text);
            let p = &r.pages[0];
            assert_eq!(p.jpeg, b"\nendstream\nendobj\n%%EOF\n");
            assert_eq!(p.upside_down, upside_down);
            let q = p.geometry;
            for (got, want) in [
                (q.dpi, g.dpi),
                (q.cx, g.cx),
                (q.cy, g.cy),
                (q.paper_w, g.paper_w),
                (q.paper_h, g.paper_h),
                (q.skew * 1000.0, g.skew * 1000.0),
            ] {
                assert!((got - want).abs() < 0.05, "{got} != {want}");
            }
        }
    }

    #[test]
    fn refuses_edited_or_cut_files() {
        let (pdf, _) = sample(false);
        let mut edited = pdf.clone();
        edited.extend_from_slice(b"40 0 obj\n<< >>\nendobj\nxref\nstartxref\n1\n%%EOF\n");
        assert!(read_pdf(&edited).is_none());
        assert!(read_pdf(&pdf[..pdf.len() - 10]).is_none());
        assert!(read_pdf(b"%PDF-1.4\n").is_none());
    }
}

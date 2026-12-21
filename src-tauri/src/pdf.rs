//! A minimal PDF writer: one page per image, each embedded as a JPEG at its own size.

use crate::images;
use std::{
    io::{self, Write},
    path::Path,
};

pub struct Page {
    jpeg: Vec<u8>,
    width: u32,
    height: u32,
    gray: bool,
}

impl Page {
    /// `keep` embeds JPEGs that need no change as they are: instant, and no second quality loss.
    pub fn from_file(path: &Path, max_side: u32, quality: u8, keep: bool) -> Result<Page, String> {
        if keep {
            if let Some((jpeg, width, height, gray)) = images::jpeg_passthrough(path, max_side) {
                return Ok(Page { jpeg, width, height, gray });
            }
        }
        let image = images::load(path)?;
        let rgb = images::flatten_rgb(images::fit(image.img, max_side));
        let mut jpeg = Vec::new();
        images::write_jpeg(&mut jpeg, &rgb, quality, image.icc.as_deref())?;
        Ok(Page { jpeg, width: rgb.width(), height: rgb.height(), gray: false })
    }
}

/// Counts what goes through, for the offsets in the cross-reference table.
struct Counted<W> {
    inner: W,
    pos: usize,
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.pos += n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub fn write(pages: &[Page], out: impl Write) -> io::Result<()> {
    let mut out = Counted { inner: out, pos: 0 };
    let mut offsets: Vec<usize> = Vec::new();
    out.write_all(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n")?;

    // Objects: 1 catalog, 2 pages, then per page: page, contents, image.
    let page_id = |i: usize| 3 + i * 3;
    let mut obj = |out: &mut Counted<_>, parts: &[&[u8]]| -> io::Result<()> {
        offsets.push(out.pos);
        write!(out, "{} 0 obj\n", offsets.len())?;
        for part in parts {
            out.write_all(part)?;
        }
        out.write_all(b"\nendobj\n")
    };

    obj(&mut out, &[b"<< /Type /Catalog /Pages 2 0 R >>"])?;
    let kids: Vec<String> = (0..pages.len()).map(|i| format!("{} 0 R", page_id(i))).collect();
    obj(&mut out, &[format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), pages.len()).as_bytes()])?;

    for (i, p) in pages.iter().enumerate() {
        // 96 dpi: a 1920 px wide photo becomes a 20 inch page, the way image viewers print it.
        let (w, h) = (p.width as f64 * 0.75, p.height as f64 * 0.75);
        let id = page_id(i);
        let page = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w:.2} {h:.2}] /Resources << /XObject << /Im0 {} 0 R >> >> /Contents {} 0 R >>",
            id + 2,
            id + 1
        );
        obj(&mut out, &[page.as_bytes()])?;
        let content = format!("q {w:.2} 0 0 {h:.2} 0 0 cm /Im0 Do Q");
        obj(&mut out, &[format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).as_bytes()])?;
        let head = format!(
            "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /{} /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            p.width,
            p.height,
            if p.gray { "DeviceGray" } else { "DeviceRGB" },
            p.jpeg.len()
        );
        obj(&mut out, &[head.as_bytes(), &p.jpeg, b"\nendstream"])?;
    }

    let xref = out.pos;
    write!(out, "xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1)?;
    for o in &offsets {
        write!(out, "{o:010} 00000 n \n")?;
    }
    write!(out, "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len() + 1)?;
    out.flush()
}

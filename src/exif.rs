//! Reads the EXIF orientation tag from a picture file's bytes. Uses nothing but
//! the standard library, so the fuzz target in `fuzz/` can build it alone.

/// Orientation from a whole or partial picture file's bytes.
pub fn exif_orientation(data: &[u8]) -> Option<u16> {
    // EXIF payloads in PNG/WebP sometimes keep the JPEG "Exif\0\0" prefix.
    let tiff = |b: &[u8]| tiff_orientation(b.strip_prefix(b"Exif\0\0").unwrap_or(b));
    match data.get(..4)? {
        [0xFF, 0xD8, ..] => jpeg_exif_orientation(data),
        b"II*\0" | b"MM\0*" => tiff_orientation(data),
        [0x89, b'P', b'N', b'G'] => {
            // Chunks: length (BE u32), type, data, CRC.
            let mut i = 8;
            while i + 8 <= data.len() {
                let len = u32::from_be_bytes(data[i..i + 4].try_into().ok()?) as usize;
                let kind = &data[i + 4..i + 8];
                let body = data.get(i + 8..(i + 8).checked_add(len)?)?;
                if kind == b"eXIf" {
                    return tiff(body);
                }
                if kind == b"IEND" {
                    return None;
                }
                i += 12 + len;
            }
            None
        }
        b"RIFF" if data.get(8..12) == Some(b"WEBP") => {
            // Chunks: FourCC, length (LE u32), data padded to even length.
            let mut i = 12;
            while i + 8 <= data.len() {
                let len = u32::from_le_bytes(data[i + 4..i + 8].try_into().ok()?) as usize;
                let body = data.get(i + 8..(i + 8).checked_add(len)?)?;
                if &data[i..i + 4] == b"EXIF" {
                    return tiff(body);
                }
                i += 8 + len + (len & 1);
            }
            None
        }
        _ => None,
    }
}

/// Orientation tag (0x0112) of a JPEG's EXIF block, if any.
fn jpeg_exif_orientation(data: &[u8]) -> Option<u16> {
    if data.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= data.len() && data[i] == 0xFF {
        let marker = data[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        let seg = data.get(i + 4..i + 2 + len)?;
        if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            return tiff_orientation(&seg[6..]);
        }
        i += 2 + len;
    }
    None
}

fn tiff_orientation(t: &[u8]) -> Option<u16> {
    let be = match t.get(..2)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = [*t.get(o)?, *t.get(o + 1)?];
        Some(if be {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = [*t.get(o)?, *t.get(o + 1)?, *t.get(o + 2)?, *t.get(o + 3)?];
        Some(if be {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        })
    };
    let ifd = u32_at(4)? as usize;
    let n = u16_at(ifd)? as usize;
    for k in 0..n {
        let e = ifd + 2 + k * 12;
        if u16_at(e)? == 0x0112 {
            return u16_at(e + 8);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A little-endian TIFF header with one IFD entry: orientation = `o`.
    fn tiff_with_orientation(o: u16) -> Vec<u8> {
        let mut t = b"II*\0".to_vec();
        t.extend(8u32.to_le_bytes()); // IFD at 8
        t.extend(1u16.to_le_bytes()); // one entry
        t.extend(0x0112u16.to_le_bytes()); // Orientation
        t.extend(3u16.to_le_bytes()); // SHORT
        t.extend(1u32.to_le_bytes()); // count
        t.extend(o.to_le_bytes());
        t.extend([0, 0]);
        t.extend(0u32.to_le_bytes()); // no next IFD
        t
    }

    #[test]
    fn orientation_read_from_tiff_png_and_webp() {
        let tiff = tiff_with_orientation(6);
        assert_eq!(exif_orientation(&tiff), Some(6), "TIFF/DNG");

        let chunk = |kind: &[u8], body: &[u8]| {
            let mut c = (body.len() as u32).to_be_bytes().to_vec();
            c.extend(kind);
            c.extend(body);
            c.extend([0, 0, 0, 0]); // CRC (not checked)
            c
        };
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(chunk(b"IHDR", &[0; 13]));
        png.extend(chunk(b"IDAT", &[0; 5]));
        png.extend(chunk(b"eXIf", &tiff));
        png.extend(chunk(b"IEND", &[]));
        assert_eq!(exif_orientation(&png), Some(6), "PNG eXIf after the pixels");

        let mut exif = b"Exif\0\0".to_vec();
        exif.extend(tiff_with_orientation(8));
        let mut body = b"WEBP".to_vec();
        for (fourcc, data) in [(&b"VP8 "[..], &[0u8; 3][..]), (b"EXIF", &exif[..])] {
            body.extend(fourcc);
            body.extend((data.len() as u32).to_le_bytes());
            body.extend(data);
            if data.len() % 2 == 1 {
                body.push(0);
            }
        }
        let mut webp = b"RIFF".to_vec();
        webp.extend((body.len() as u32).to_le_bytes());
        webp.extend(body);
        assert_eq!(
            exif_orientation(&webp),
            Some(8),
            "WebP EXIF, odd chunk padded"
        );

        // Truncated or bogus input never panics.
        for n in 0..png.len() {
            let _ = exif_orientation(&png[..n]);
        }
        for n in 0..webp.len() {
            let _ = exif_orientation(&webp[..n]);
        }
        assert_eq!(exif_orientation(b"GIF89a"), None);
    }

    fn tiff_le(orientation: u16) -> Vec<u8> {
        let mut t = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&0x0112u16.to_le_bytes());
        t.extend_from_slice(&3u16.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&orientation.to_le_bytes());
        t.extend_from_slice(&[0, 0]);
        t
    }

    #[test]
    fn tiff_orientation_reads_both_byte_orders() {
        assert_eq!(tiff_orientation(&tiff_le(6)), Some(6));
        let mut be = b"MM\0*".to_vec();
        be.extend_from_slice(&8u32.to_be_bytes());
        be.extend_from_slice(&1u16.to_be_bytes());
        be.extend_from_slice(&0x0112u16.to_be_bytes());
        be.extend_from_slice(&3u16.to_be_bytes());
        be.extend_from_slice(&1u32.to_be_bytes());
        be.extend_from_slice(&6u16.to_be_bytes());
        be.extend_from_slice(&[0, 0]);
        assert_eq!(tiff_orientation(&be), Some(6));
        assert_eq!(exif_orientation(&be), Some(6));
        // Out-of-range values come back as stored; from_exif ignores them.
        assert_eq!(tiff_orientation(&tiff_le(0)), Some(0));
        assert_eq!(tiff_orientation(&tiff_le(9)), Some(9));
    }

    #[test]
    fn malformed_tiff_gives_none_without_panicking() {
        assert_eq!(tiff_orientation(b""), None);
        assert_eq!(tiff_orientation(b"XX*\0\x08\0\0\0"), None);
        // IFD offset past the end.
        assert_eq!(tiff_orientation(b"II*\0\xff\xff\0\0"), None);
        // Zero entries.
        assert_eq!(tiff_orientation(b"II*\0\x08\0\0\0\0\0"), None);
        // Entry cut short.
        assert_eq!(tiff_orientation(&tiff_le(6)[..18]), None);
        assert_eq!(exif_orientation(b"II*"), None);
    }

    #[test]
    fn malformed_jpeg_app1_gives_none_without_panicking() {
        let mut ok = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let tiff = tiff_le(6);
        ok.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        ok.extend_from_slice(b"Exif\0\0");
        ok.extend_from_slice(&tiff);
        assert_eq!(jpeg_exif_orientation(&ok), Some(6));
        // APP1 length claims more than the data holds.
        assert_eq!(jpeg_exif_orientation(&ok[..ok.len() - 4]), None);
        // Segment lengths below 2.
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8, 0xFF, 0xE1, 0, 0]), None);
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8, 0xFF, 0xE1, 0, 1]), None);
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8]), None);
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]), None);
        assert_eq!(jpeg_exif_orientation(b"not a jpeg"), None);
    }
}

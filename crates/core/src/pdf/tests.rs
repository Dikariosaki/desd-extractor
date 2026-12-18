use std::io::Write;

use super::*;

fn entry(off: usize) -> String {
    format!("{:010} 00000 n \n", off)
}

/// PDF clásico: 1 = catálogo, 2 = Pages, 3.. = páginas.
fn classic_pdf(pages: u32) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offs = Vec::new();
    offs.push(out.len());
    out.extend(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    offs.push(out.len());
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", 3 + i)).collect();
    out.extend(format!("2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {pages} >>\nendobj\n").as_bytes());
    for i in 0..pages {
        offs.push(out.len());
        out.extend(format!("{} 0 obj\n<< /Type /Page /Parent 2 0 R >>\nendobj\n", 3 + i).as_bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len() + 1).as_bytes());
    for o in &offs {
        out.extend(entry(*o).as_bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offs.len() + 1).as_bytes());
    out
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

/// PDF con object stream (obj 1 y 2 dentro del 4) y xref stream (obj 5).
fn xref_stream_pdf(count: u32, predictor: bool) -> Vec<u8> {
    let mut out = b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let page_off = out.len();
    out.extend(b"3 0 obj\n<< /Type /Page /Parent 2 0 R >>\nendobj\n");

    let o1 = "<< /Type /Catalog /Pages 2 0 R >>";
    let o2 = format!("<< /Type /Pages /Kids [3 0 R] /Count {count} >>");
    let header = format!("1 0 2 {} ", o1.len() + 1);
    let body = format!("{header}{o1}\n{o2}\n");
    let comp = zlib(body.as_bytes());
    let stm_off = out.len();
    out.extend(format!("4 0 obj\n<< /Type /ObjStm /N 2 /First {} /Filter /FlateDecode /Length {} >>\nstream\n", header.len(), comp.len()).as_bytes());
    out.extend(&comp);
    out.extend(b"\nendstream\nendobj\n");

    let xs_off = out.len();
    // W = [1 2 1]; objetos 0..=5
    let rows: Vec<[u8; 4]> = vec![
        [0, 0, 0, 255],
        [2, 0, 4, 0],
        [2, 0, 4, 1],
        [1, (page_off >> 8) as u8, page_off as u8, 0],
        [1, (stm_off >> 8) as u8, stm_off as u8, 0],
        [1, (xs_off >> 8) as u8, xs_off as u8, 0],
    ];
    let mut raw = Vec::new();
    let mut prev = [0u8; 4];
    for r in &rows {
        if predictor {
            raw.push(2);
            for i in 0..4 {
                raw.push(r[i].wrapping_sub(prev[i]));
            }
            prev = *r;
        } else {
            raw.extend(r);
        }
    }
    let comp = zlib(&raw);
    let parms = if predictor { "/DecodeParms << /Predictor 12 /Columns 4 >> " } else { "" };
    out.extend(
        format!("5 0 obj\n<< /Type /XRef /Size 6 /W [1 2 1] /Root 1 0 R /Filter /FlateDecode {parms}/Length {} >>\nstream\n", comp.len()).as_bytes(),
    );
    out.extend(&comp);
    out.extend(format!("\nendstream\nendobj\nstartxref\n{xs_off}\n%%EOF\n").as_bytes());
    out
}

fn count(bytes: &[u8]) -> Result<PageCount> {
    count_pages_fast(bytes)
}

#[test]
fn clasico_varias_paginas() {
    for n in [1, 2, 7, 250] {
        let pc = count(&classic_pdf(n)).unwrap();
        assert_eq!(pc.pages, n);
        assert_eq!(pc.method, Method::Tail);
    }
}

#[test]
fn actualizacion_incremental_con_prev() {
    let mut pdf = classic_pdf(2);
    let old_xref = {
        let s = find_last(&pdf, b"startxref").unwrap();
        parse_uint(&pdf, s + 9).unwrap().0
    };
    let o2 = pdf.len();
    pdf.extend(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>\nendobj\n");
    let o5 = pdf.len();
    pdf.extend(b"5 0 obj\n<< /Type /Page /Parent 2 0 R >>\nendobj\n");
    let new_xref = pdf.len();
    pdf.extend(format!("xref\n2 1\n{}5 1\n{}", entry(o2), entry(o5)).as_bytes());
    pdf.extend(format!("trailer\n<< /Size 6 /Root 1 0 R /Prev {old_xref} >>\nstartxref\n{new_xref}\n%%EOF\n").as_bytes());
    assert_eq!(count(&pdf).unwrap().pages, 3);
}

#[test]
fn xref_stream_con_objstm() {
    assert_eq!(count(&xref_stream_pdf(42, false)).unwrap().pages, 42);
}

#[test]
fn xref_stream_con_predictor_png() {
    assert_eq!(count(&xref_stream_pdf(13, true)).unwrap().pages, 13);
}

#[test]
fn linearizado() {
    let mut body = String::from("%PDF-1.4\n1 0 obj\n<< /Linearized 1 /L 0000000000 /N 7 /O 3 >>\nendobj\n");
    body.push_str(&"x".repeat(500));
    let total = body.len();
    let body = body.replace("0000000000", &format!("{total:010}"));
    let pc = count(body.as_bytes()).unwrap();
    assert_eq!((pc.pages, pc.method), (7, Method::Linearized));
    // /L no coincide con el tamaño real: se ignora
    assert_eq!(linearized_pages(&body.as_bytes()[..1024.min(body.len())], total as u64 + 1), None);
}

#[test]
fn basura_y_vacios_fallan() {
    assert!(count(b"").is_err());
    assert!(count(b"esto no es un pdf, es texto plano de relleno para pasar los 32 bytes").is_err());
    let mut t = classic_pdf(3);
    t.truncate(t.len() / 2);
    assert!(count(&t).is_err());
    assert!(count_pages_with_fallback(&b"%PDF-1.4 basura basura basura basura basura"[..]).is_err());
}

#[test]
fn coincide_con_lopdf() {
    use lopdf::{dictionary, Document, Object};
    for n in [1usize, 5, 40] {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let mut kids: Vec<Object> = Vec::new();
        for _ in 0..n {
            let id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            });
            kids.push(id.into());
        }
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => kids, "Count" => n as i64,
        }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        let mut buf = Vec::new();
        doc.save_to(&mut buf).unwrap();
        let ours = count_pages_with_fallback(&buf[..]).unwrap();
        assert_eq!(ours.pages as usize, n, "método {:?}", ours.method);
        assert_eq!(Document::load_mem(&buf).unwrap().get_pages().len(), n);
    }
}

#[test]
fn archivo_real_en_disco() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.pdf");
    std::fs::write(&p, classic_pdf(9)).unwrap();
    let pc = count_pages_path(&p).unwrap();
    assert_eq!(pc.pages, 9);
}

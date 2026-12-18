//! Conteo de páginas PDF con el mínimo de lecturas posible (pensado para SMB).
//!
//! Camino rápido (sin leer el archivo completo, solo lecturas posicionales pequeñas):
//! 0. PDF linealizado: `/N` del diccionario de linealización (1 lectura).
//! 1. Cola del archivo: `startxref` → xref (clásico o stream, con `/Prev`) → `/Root` → `/Pages /Count`.
//!
//! Si el camino rápido falla se lee el archivo completo y se usa `lopdf`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use flate2::read::ZlibDecoder;

// ───────────────────────── Acceso posicional ─────────────────────────

pub trait ReadAt {
    fn len(&self) -> u64;
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
}

pub struct FileSource {
    file: File,
    len: u64,
}

impl FileSource {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = open_shared(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

#[cfg(windows)]
fn open_shared(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4; // READ | WRITE | DELETE
    const FILE_FLAG_RANDOM_ACCESS: u32 = 0x1000_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_RANDOM_ACCESS)
        .open(path)
}

#[cfg(not(windows))]
fn open_shared(path: &Path) -> io::Result<File> {
    File::open(path)
}

impl ReadAt for FileSource {
    fn len(&self) -> u64 {
        self.len
    }
    #[cfg(windows)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        use std::os::windows::fs::FileExt;
        self.file.seek_read(buf, offset)
    }
    #[cfg(unix)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        FileExt::read_at(&self.file, buf, offset)
    }
}

impl ReadAt for [u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let off = offset as usize;
        if off >= <[u8]>::len(self) {
            return Ok(0);
        }
        let n = buf.len().min(<[u8]>::len(self) - off);
        buf[..n].copy_from_slice(&self[off..off + n]);
        Ok(n)
    }
}

/// Lee hasta `max` bytes desde `offset` (acotado por el tamaño del archivo).
pub fn read_range<S: ReadAt + ?Sized>(src: &S, offset: u64, max: u64) -> io::Result<Vec<u8>> {
    let len = src.len();
    if offset >= len {
        return Ok(Vec::new());
    }
    let want = max.min(len - offset) as usize;
    let mut buf = vec![0u8; want];
    let mut got = 0;
    while got < want {
        let n = src.read_at(&mut buf[got..], offset + got as u64)?;
        if n == 0 {
            break;
        }
        got += n;
    }
    buf.truncate(got);
    Ok(buf)
}

// ───────────────────────── Resultado ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Linearized,
    Tail,
    Full,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Linearized => "linearized",
            Method::Tail => "tail",
            Method::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PageCount {
    pub pages: u32,
    pub method: Method,
}

/// Tamaño máximo que se lee completo en el respaldo con `lopdf`.
pub const FULL_READ_CAP: u64 = 256 * 1024 * 1024;

/// Cuenta las páginas de un archivo: camino rápido y, si falla, respaldo con `lopdf`.
pub fn count_pages_path(path: &Path) -> Result<PageCount> {
    let src = FileSource::open(path).with_context(|| "no se pudo abrir")?;
    count_pages_with_fallback(&src)
}

pub fn count_pages_with_fallback<S: ReadAt + ?Sized>(src: &S) -> Result<PageCount> {
    let fast_err = match count_pages_fast(src) {
        Ok(pc) => return Ok(pc),
        Err(e) => e,
    };
    let len = src.len();
    if len == 0 {
        bail!("archivo vacío");
    }
    if len > FULL_READ_CAP {
        return Err(fast_err.context("demasiado grande para el respaldo completo"));
    }
    let bytes = read_range(src, 0, len)?;
    if find(&bytes[..bytes.len().min(1024)], b"%PDF-").is_none() {
        bail!("no es un PDF");
    }
    let parsed = std::panic::catch_unwind(|| lopdf::Document::load_mem(&bytes).map(|d| d.get_pages().len()));
    match parsed {
        Ok(Ok(n)) if n > 0 => Ok(PageCount { pages: n as u32, method: Method::Full }),
        Ok(Ok(_)) => Err(anyhow!("el PDF no tiene páginas")),
        Ok(Err(e)) => Err(anyhow!("PDF ilegible: {e} (camino rápido: {fast_err})")),
        Err(_) => Err(anyhow!("PDF ilegible (el analizador falló)")),
    }
}

/// Camino rápido: linealizado o cola del archivo.
pub fn count_pages_fast<S: ReadAt + ?Sized>(src: &S) -> Result<PageCount> {
    let len = src.len();
    if len < 32 {
        bail!("archivo demasiado pequeño");
    }
    let head = read_range(src, 0, 1024)?;
    if find(&head, b"%PDF-").is_none() {
        bail!("no es un PDF");
    }
    if let Some(n) = linearized_pages(&head, len) {
        return Ok(PageCount { pages: n, method: Method::Linearized });
    }

    let tail_len = len.min(2048);
    let tail = read_range(src, len - tail_len, tail_len)?;
    let sx = find_last(&tail, b"startxref").ok_or_else(|| anyhow!("sin startxref"))?;
    let (xref_off, _) = parse_uint(&tail, sx + 9).ok_or_else(|| anyhow!("startxref inválido"))?;
    if xref_off >= len {
        bail!("startxref fuera del archivo");
    }

    let mut r = Resolver { src, len, cache: HashMap::new() };
    let first = r.load_section(xref_off)?;
    let root_ref = dict_ref(first.dict(), b"/Root").ok_or_else(|| anyhow!("sin /Root"))?;
    let root = r.get_object(xref_off, root_ref)?;
    let pages_ref = dict_ref(&root, b"/Pages").ok_or_else(|| anyhow!("sin /Pages"))?;
    let pages = r.get_object(xref_off, pages_ref)?;
    if dict_ref(&pages, b"/Count").is_some() {
        bail!("/Count indirecto");
    }
    let n = dict_uint(&pages, b"/Count").ok_or_else(|| anyhow!("sin /Count"))?;
    if n == 0 || n > 10_000_000 {
        bail!("/Count sospechoso: {n}");
    }
    Ok(PageCount { pages: n as u32, method: Method::Tail })
}

fn linearized_pages(head: &[u8], file_len: u64) -> Option<u32> {
    let p = find(head, b"/Linearized")?;
    let rest = &head[p..];
    let end = find(rest, b"endobj").unwrap_or(rest.len());
    let rest = &rest[..end];
    // /L debe coincidir con el tamaño real: si no, el archivo se modificó después.
    if dict_uint(rest, b"/L")? != file_len {
        return None;
    }
    let n = dict_uint(rest, b"/N")?;
    (n > 0 && n < 10_000_000).then_some(n as u32)
}

// ───────────────────────── Resolución de objetos ─────────────────────────

enum Entry {
    Free,
    Offset(u64),
    InStream { stm: u32 },
}

struct Classic {
    subs: Vec<(u64, u64, u64)>, // (primer objeto, cantidad, offset de datos)
    trailer: Vec<u8>,
}

struct StreamTable {
    dict: Vec<u8>,
    index: Vec<(u64, u64)>,
    w: [usize; 3],
    data: Vec<u8>,
}

enum Section {
    Classic(Classic),
    Stream(StreamTable),
}

impl Section {
    fn dict(&self) -> &[u8] {
        match self {
            Section::Classic(c) => &c.trailer,
            Section::Stream(s) => &s.dict,
        }
    }
}

struct Resolver<'a, S: ReadAt + ?Sized> {
    src: &'a S,
    len: u64,
    cache: HashMap<u64, std::rc::Rc<Section>>,
}

impl<S: ReadAt + ?Sized> Resolver<'_, S> {
    fn load_section(&mut self, off: u64) -> Result<std::rc::Rc<Section>> {
        if let Some(s) = self.cache.get(&off) {
            return Ok(s.clone());
        }
        let probe = read_range(self.src, off, 32)?;
        let i = skip_ws(&probe, 0);
        let sec = if probe[i..].starts_with(b"xref") {
            Section::Classic(self.load_classic(off + i as u64 + 4)?)
        } else if probe.get(i).is_some_and(u8::is_ascii_digit) {
            let (dict, data) = self.read_stream_object(off)?;
            let w_arr = dict_uints(&dict, b"/W").ok_or_else(|| anyhow!("xref stream sin /W"))?;
            if w_arr.len() != 3 || w_arr.iter().any(|&x| x > 8) {
                bail!("/W inválido");
            }
            let w = [w_arr[0] as usize, w_arr[1] as usize, w_arr[2] as usize];
            let index = match dict_uints(&dict, b"/Index") {
                Some(v) if v.len() % 2 == 0 && !v.is_empty() => v.chunks(2).map(|c| (c[0], c[1])).collect(),
                _ => vec![(0, dict_uint(&dict, b"/Size").ok_or_else(|| anyhow!("xref stream sin /Size"))?)],
            };
            Section::Stream(StreamTable { dict, index, w, data })
        } else {
            bail!("no hay xref en el offset indicado");
        };
        let rc = std::rc::Rc::new(sec);
        self.cache.insert(off, rc.clone());
        Ok(rc)
    }

    fn load_classic(&mut self, mut pos: u64) -> Result<Classic> {
        let mut subs = Vec::new();
        loop {
            if subs.len() > 4096 {
                bail!("demasiadas subsecciones xref");
            }
            let chunk = read_range(self.src, pos, 96)?;
            let i = skip_ws(&chunk, 0);
            if chunk[i..].starts_with(b"trailer") {
                let tpos = pos + i as u64 + 7;
                let mut trailer = read_range(self.src, tpos, 2048)?;
                if let Some(e) = find(&trailer, b"startxref") {
                    trailer.truncate(e);
                }
                return Ok(Classic { subs, trailer });
            }
            let (first, j) = parse_uint(&chunk, i).ok_or_else(|| anyhow!("subsección xref inválida"))?;
            let (count, j) = parse_uint(&chunk, j).ok_or_else(|| anyhow!("subsección xref inválida"))?;
            let j = skip_ws(&chunk, j);
            let data_start = pos + j as u64;
            subs.push((first, count, data_start));
            pos = data_start + count * 20;
            if pos >= self.len {
                bail!("xref fuera del archivo");
            }
        }
    }

    /// Busca el objeto en la sección `off` y, si no está, en `/XRefStm` y `/Prev`.
    fn lookup(&mut self, off: u64, obj: u32, depth: u32) -> Result<Option<Entry>> {
        if depth > 64 {
            bail!("cadena /Prev demasiado larga");
        }
        let sec = self.load_section(off)?;
        let found = match &*sec {
            Section::Classic(c) => {
                let mut f = None;
                for &(first, count, ds) in &c.subs {
                    let o = obj as u64;
                    if o >= first && o < first + count {
                        let e = read_range(self.src, ds + (o - first) * 20, 20)?;
                        if e.len() < 18 || e[10] != b' ' {
                            bail!("entrada xref inválida");
                        }
                        let offset: u64 = std::str::from_utf8(&e[..10])?.parse()?;
                        f = Some(match e[17] {
                            b'n' => Entry::Offset(offset),
                            b'f' => Entry::Free,
                            _ => bail!("entrada xref inválida"),
                        });
                        break;
                    }
                }
                f
            }
            Section::Stream(t) => stream_entry(t, obj)?,
        };
        if found.is_some() {
            return Ok(found);
        }
        if let Some(x) = dict_uint(sec.dict(), b"/XRefStm") {
            if let Some(e) = self.lookup(x, obj, depth + 1)? {
                return Ok(Some(e));
            }
        }
        match dict_uint(sec.dict(), b"/Prev") {
            Some(p) if p < self.len => self.lookup(p, obj, depth + 1),
            _ => Ok(None),
        }
    }

    /// Cuerpo (entre `obj` y `endobj`) del objeto `obj`.
    fn get_object(&mut self, xref_off: u64, obj: u32) -> Result<Vec<u8>> {
        match self.lookup(xref_off, obj, 0)? {
            Some(Entry::Offset(o)) => self.read_object_at(o, obj),
            Some(Entry::InStream { stm }) => self.read_from_objstm(xref_off, stm, obj),
            Some(Entry::Free) => bail!("objeto {obj} libre"),
            None => bail!("objeto {obj} no encontrado en el xref"),
        }
    }

    fn read_object_at(&self, off: u64, obj: u32) -> Result<Vec<u8>> {
        for size in [2048u64, 32 * 1024, 512 * 1024, 4 * 1024 * 1024] {
            let buf = read_range(self.src, off, size)?;
            let (n, i) = parse_uint(&buf, 0).ok_or_else(|| anyhow!("cabecera de objeto inválida"))?;
            let (_g, i) = parse_uint(&buf, i).ok_or_else(|| anyhow!("cabecera de objeto inválida"))?;
            let i = skip_ws(&buf, i);
            if n != obj as u64 || !buf[i..].starts_with(b"obj") {
                bail!("el offset del objeto {obj} no coincide");
            }
            if let Some(e) = find(&buf[i + 3..], b"endobj") {
                return Ok(buf[i + 3..i + 3 + e].to_vec());
            }
            if (buf.len() as u64) < size {
                return Ok(buf[i + 3..].to_vec());
            }
        }
        bail!("objeto {obj} demasiado grande")
    }

    /// Devuelve `(diccionario, datos decodificados)` de un objeto stream.
    fn read_stream_object(&self, off: u64) -> Result<(Vec<u8>, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut stream_pos = None;
        for size in [2048u64, 16 * 1024, 256 * 1024] {
            buf = read_range(self.src, off, size)?;
            if let Some(p) = find(&buf, b"stream") {
                stream_pos = Some(p);
                break;
            }
            if (buf.len() as u64) < size {
                break;
            }
        }
        let sp = stream_pos.ok_or_else(|| anyhow!("objeto sin stream"))?;
        let dict = buf[..sp].to_vec();
        if dict_ref(&dict, b"/Length").is_some() {
            bail!("/Length indirecto");
        }
        let length = dict_uint(&dict, b"/Length").ok_or_else(|| anyhow!("stream sin /Length"))?;
        if length > 64 * 1024 * 1024 {
            bail!("stream demasiado grande");
        }
        let mut ds = sp + 6;
        if buf.get(ds) == Some(&b'\r') && buf.get(ds + 1) == Some(&b'\n') {
            ds += 2;
        } else if matches!(buf.get(ds), Some(b'\n') | Some(b'\r')) {
            ds += 1;
        }
        let raw = read_range(self.src, off + ds as u64, length)?;
        if (raw.len() as u64) < length {
            bail!("stream truncado");
        }
        let mut data = if find(&dict, b"/FlateDecode").is_some() {
            let mut out = Vec::new();
            ZlibDecoder::new(&raw[..]).read_to_end(&mut out).context("inflate falló")?;
            out
        } else if find(&dict, b"/Filter").is_some() {
            bail!("filtro no soportado");
        } else {
            raw
        };
        if let Some(pred) = dict_uint(&dict, b"/Predictor") {
            if pred >= 10 {
                if let Some(c) = dict_uint(&dict, b"/Colors") {
                    if c != 1 {
                        bail!("/Colors no soportado");
                    }
                }
                if let Some(b) = dict_uint(&dict, b"/BitsPerComponent") {
                    if b != 8 {
                        bail!("/BitsPerComponent no soportado");
                    }
                }
                let cols = dict_uint(&dict, b"/Columns").unwrap_or(1) as usize;
                data = png_unpredict(&data, cols)?;
            } else if pred != 1 {
                bail!("predictor no soportado");
            }
        }
        Ok((dict, data))
    }

    fn read_from_objstm(&mut self, xref_off: u64, stm: u32, obj: u32) -> Result<Vec<u8>> {
        let off = match self.lookup(xref_off, stm, 0)? {
            Some(Entry::Offset(o)) => o,
            _ => bail!("object stream {stm} no localizable"),
        };
        let header = self.read_object_at_header(off, stm)?;
        let (dict, data) = self.read_stream_object(off)?;
        let _ = header;
        let n = dict_uint(&dict, b"/N").ok_or_else(|| anyhow!("objstm sin /N"))? as usize;
        let first = dict_uint(&dict, b"/First").ok_or_else(|| anyhow!("objstm sin /First"))? as usize;
        let mut pairs = Vec::with_capacity(n);
        let mut i = 0;
        for _ in 0..n {
            let Some((num, j)) = parse_uint(&data, i) else { break };
            let Some((o, j)) = parse_uint(&data, j) else { break };
            pairs.push((num, o as usize));
            i = j;
        }
        let pos = pairs.iter().position(|&(num, _)| num == obj as u64).ok_or_else(|| anyhow!("objeto {obj} no está en su objstm"))?;
        let start = first + pairs[pos].1;
        let end = pairs.get(pos + 1).map(|p| first + p.1).unwrap_or(data.len());
        if start > end || end > data.len() {
            bail!("objstm inconsistente");
        }
        Ok(data[start..end].to_vec())
    }

    fn read_object_at_header(&self, off: u64, expect: u32) -> Result<()> {
        let buf = read_range(self.src, off, 32)?;
        let (n, _) = parse_uint(&buf, 0).ok_or_else(|| anyhow!("cabecera inválida"))?;
        if n != expect as u64 {
            bail!("el offset del objeto {expect} no coincide");
        }
        Ok(())
    }
}

fn stream_entry(t: &StreamTable, obj: u32) -> Result<Option<Entry>> {
    let row_len = t.w[0] + t.w[1] + t.w[2];
    if row_len == 0 {
        bail!("/W vacío");
    }
    let mut row_base = 0u64;
    let o = obj as u64;
    for &(start, count) in &t.index {
        if o >= start && o < start + count {
            let r = ((row_base + (o - start)) as usize) * row_len;
            let row = t.data.get(r..r + row_len).ok_or_else(|| anyhow!("xref stream truncado"))?;
            let f = |from: usize, w: usize| row[from..from + w].iter().fold(0u64, |a, &b| (a << 8) | b as u64);
            let ty = if t.w[0] == 0 { 1 } else { f(0, t.w[0]) };
            let f2 = f(t.w[0], t.w[1]);
            return Ok(Some(match ty {
                0 => Entry::Free,
                1 => Entry::Offset(f2),
                2 => Entry::InStream { stm: f2 as u32 },
                _ => bail!("tipo de entrada xref desconocido"),
            }));
        }
        row_base += count;
    }
    Ok(None)
}

fn png_unpredict(data: &[u8], columns: usize) -> Result<Vec<u8>> {
    if columns == 0 {
        bail!("/Columns inválido");
    }
    let row = columns + 1;
    let mut out = Vec::with_capacity(data.len() / row * columns);
    let mut prev = vec![0u8; columns];
    for chunk in data.chunks(row) {
        if chunk.len() < row {
            bail!("predictor: fila incompleta");
        }
        let mut cur = chunk[1..].to_vec();
        match chunk[0] {
            0 => {}
            1 => {
                for i in 1..columns {
                    cur[i] = cur[i].wrapping_add(cur[i - 1]);
                }
            }
            2 => {
                for i in 0..columns {
                    cur[i] = cur[i].wrapping_add(prev[i]);
                }
            }
            3 => {
                for i in 0..columns {
                    let left = if i > 0 { cur[i - 1] } else { 0 };
                    cur[i] = cur[i].wrapping_add(((left as u16 + prev[i] as u16) / 2) as u8);
                }
            }
            4 => {
                for i in 0..columns {
                    let a = if i > 0 { cur[i - 1] as i32 } else { 0 };
                    let b = prev[i] as i32;
                    let c = if i > 0 { prev[i - 1] as i32 } else { 0 };
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    let pred = if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c };
                    cur[i] = cur[i].wrapping_add(pred as u8);
                }
            }
            _ => bail!("predictor: filtro PNG desconocido"),
        }
        out.extend_from_slice(&cur);
        prev = cur;
    }
    Ok(out)
}

// ───────────────────────── Utilidades de bytes ─────────────────────────

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0)
}

fn is_delim(b: u8) -> bool {
    is_ws(b) || matches!(b, b'/' | b'[' | b']' | b'<' | b'>' | b'(' | b')' | b'%')
}

fn skip_ws(buf: &[u8], mut i: usize) -> usize {
    while i < buf.len() && is_ws(buf[i]) {
        i += 1;
    }
    i
}

pub(crate) fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn find_last(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).rposition(|w| w == needle)
}

/// Entero sin signo desde `pos` (saltando espacios). Devuelve `(valor, posición siguiente)`.
fn parse_uint(buf: &[u8], pos: usize) -> Option<(u64, usize)> {
    let mut i = skip_ws(buf, pos);
    let start = i;
    let mut v: u64 = 0;
    while i < buf.len() && buf[i].is_ascii_digit() {
        v = v.checked_mul(10)?.checked_add((buf[i] - b'0') as u64)?;
        i += 1;
    }
    (i > start).then_some((v, i))
}

/// Posición justo después de la clave (`/Key`) cuando va seguida de un delimitador.
fn find_key(dict: &[u8], key: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(p) = find(&dict[from..], key) {
        let end = from + p + key.len();
        if end >= dict.len() || is_delim(dict[end]) {
            return Some(end);
        }
        from = from + p + 1;
    }
    None
}

fn dict_uint(dict: &[u8], key: &[u8]) -> Option<u64> {
    let p = find_key(dict, key)?;
    parse_uint(dict, p).map(|(v, _)| v)
}

/// `/Key N G R` → número de objeto.
fn dict_ref(dict: &[u8], key: &[u8]) -> Option<u32> {
    let p = find_key(dict, key)?;
    let (n, i) = parse_uint(dict, p)?;
    let (_g, i) = parse_uint(dict, i)?;
    let i = skip_ws(dict, i);
    (dict.get(i) == Some(&b'R')).then_some(n as u32)
}

/// `/Key [a b c ...]` → enteros.
fn dict_uints(dict: &[u8], key: &[u8]) -> Option<Vec<u64>> {
    let p = find_key(dict, key)?;
    let i = skip_ws(dict, p);
    if dict.get(i) != Some(&b'[') {
        return None;
    }
    let mut out = Vec::new();
    let mut j = i + 1;
    loop {
        j = skip_ws(dict, j);
        match dict.get(j) {
            Some(b']') => return Some(out),
            Some(_) => {
                let (v, k) = parse_uint(dict, j)?;
                out.push(v);
                j = k;
            }
            None => return None,
        }
    }
}

#[cfg(test)]
mod tests;

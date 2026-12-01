//! A small, bounded DEFLATE decoder (RFC 1951) with the zlib (RFC 1950) and gzip (RFC 1952)
//! wrappers, for the metadata reader: compressed PNG text chunks (`zTXt`, `iTXt`) and the gzip
//! payload of NovelAI's stealth metadata. Image data never goes through here, so a plain
//! bit-by-bit decoder is fast enough, and it keeps the codec crate free of another dependency.
//!
//! Every function stops at `max_out` bytes of output and fails on malformed input; none panics.

/// Why a stream did not inflate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflateError {
    /// The input ended in the middle of the stream.
    Truncated,
    /// The stream is not valid DEFLATE (or its wrapper is not zlib / gzip).
    Malformed,
    /// The output would grow past the limit.
    TooLarge,
    /// The wrapper's checksum does not match the data.
    Checksum,
}

type Result<T> = std::result::Result<T, InflateError>;

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    bits: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, bit: 0, bits: 0 }
    }

    fn need(&mut self, n: u32) -> Result<u32> {
        while self.bits < n {
            let byte = *self.data.get(self.pos).ok_or(InflateError::Truncated)?;
            self.pos += 1;
            self.bit |= u32::from(byte) << self.bits;
            self.bits += 8;
        }
        let v = self.bit & ((1u32 << n) - 1);
        self.bit >>= n;
        self.bits -= n;
        Ok(v)
    }

    /// Drops the bits left in the current byte (before a stored block).
    fn align(&mut self) {
        self.bit = 0;
        self.bits = 0;
    }

    /// Bytes of input used so far (whole bytes, the partly used one included).
    fn consumed(&self) -> usize {
        self.pos
    }
}

/// A canonical Huffman code: how many codes of each length, and the symbols in code order.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[usize::from(l)] += 1;
        }
        counts[0] = 0;
        // over-subscribed codes are malformed (incomplete ones are allowed, as zlib does)
        let mut left: i32 = 1;
        for &c in &counts[1..] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(InflateError::Malformed);
            }
        }
        let mut offsets = [0u16; 16];
        for len in 1..15 {
            offsets[len + 1] = offsets[len] + counts[len];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[usize::from(offsets[usize::from(l)])] = sym as u16;
                offsets[usize::from(l)] += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, bits: &mut Bits<'_>) -> Result<u16> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.need(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return self.symbols.get((index + code - first) as usize).copied().ok_or(InflateError::Malformed);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(InflateError::Malformed)
    }
}

const LEN_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] =
    [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

fn push(out: &mut Vec<u8>, byte: u8, max_out: usize) -> Result<()> {
    if out.len() >= max_out {
        return Err(InflateError::TooLarge);
    }
    out.push(byte);
    Ok(())
}

fn codes(bits: &mut Bits<'_>, out: &mut Vec<u8>, lit: &Huffman, dist: &Huffman, max_out: usize) -> Result<()> {
    loop {
        let sym = lit.decode(bits)?;
        match sym {
            0..=255 => push(out, sym as u8, max_out)?,
            256 => return Ok(()),
            257..=285 => {
                let i = usize::from(sym - 257);
                let len = usize::from(LEN_BASE[i]) + bits.need(u32::from(LEN_EXTRA[i]))? as usize;
                let d = usize::from(dist.decode(bits)?);
                if d >= 30 {
                    return Err(InflateError::Malformed);
                }
                let distance = usize::from(DIST_BASE[d]) + bits.need(u32::from(DIST_EXTRA[d]))? as usize;
                if distance > out.len() {
                    return Err(InflateError::Malformed);
                }
                if out.len() + len > max_out {
                    return Err(InflateError::TooLarge);
                }
                let start = out.len() - distance;
                for k in 0..len {
                    let b = out[start + k];
                    out.push(b);
                }
            }
            _ => return Err(InflateError::Malformed),
        }
    }
}

fn fixed_tables() -> Result<(Huffman, Huffman)> {
    let mut lengths = [0u8; 288];
    lengths[..144].fill(8);
    lengths[144..256].fill(9);
    lengths[256..280].fill(7);
    lengths[280..].fill(8);
    Ok((Huffman::new(&lengths)?, Huffman::new(&[5u8; 30])?))
}

fn dynamic_tables(bits: &mut Bits<'_>) -> Result<(Huffman, Huffman)> {
    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
    let nlen = bits.need(5)? as usize + 257;
    let ndist = bits.need(5)? as usize + 1;
    let ncode = bits.need(4)? as usize + 4;
    if nlen > 286 || ndist > 30 {
        return Err(InflateError::Malformed);
    }
    let mut code_lengths = [0u8; 19];
    for &i in &ORDER[..ncode] {
        code_lengths[i] = bits.need(3)? as u8;
    }
    let code = Huffman::new(&code_lengths)?;
    let mut lengths = vec![0u8; nlen + ndist];
    let mut i = 0;
    while i < nlen + ndist {
        let sym = code.decode(bits)?;
        let (value, repeat) = match sym {
            0..=15 => {
                lengths[i] = sym as u8;
                i += 1;
                continue;
            }
            16 => {
                let prev = *lengths.get(i.wrapping_sub(1)).ok_or(InflateError::Malformed)?;
                (prev, 3 + bits.need(2)? as usize)
            }
            17 => (0, 3 + bits.need(3)? as usize),
            18 => (0, 11 + bits.need(7)? as usize),
            _ => return Err(InflateError::Malformed),
        };
        if i + repeat > nlen + ndist {
            return Err(InflateError::Malformed);
        }
        lengths[i..i + repeat].fill(value);
        i += repeat;
    }
    if lengths[256] == 0 {
        return Err(InflateError::Malformed); // no end-of-block code
    }
    Ok((Huffman::new(&lengths[..nlen])?, Huffman::new(&lengths[nlen..])?))
}

/// Inflates a raw DEFLATE stream; also returns how many input bytes it used.
fn inflate_raw_counted(data: &[u8], max_out: usize) -> Result<(Vec<u8>, usize)> {
    let mut bits = Bits::new(data);
    let mut out = Vec::with_capacity(data.len().saturating_mul(3).min(max_out).min(1 << 20));
    loop {
        let last = bits.need(1)? == 1;
        match bits.need(2)? {
            0 => {
                bits.align();
                let at = bits.pos;
                let header = data.get(at..at + 4).ok_or(InflateError::Truncated)?;
                let len = usize::from(u16::from_le_bytes([header[0], header[1]]));
                let nlen = u16::from_le_bytes([header[2], header[3]]);
                if nlen != !(len as u16) {
                    return Err(InflateError::Malformed);
                }
                let body = data.get(at + 4..at + 4 + len).ok_or(InflateError::Truncated)?;
                if out.len() + len > max_out {
                    return Err(InflateError::TooLarge);
                }
                out.extend_from_slice(body);
                bits.pos = at + 4 + len;
            }
            1 => {
                let (lit, dist) = fixed_tables()?;
                codes(&mut bits, &mut out, &lit, &dist, max_out)?;
            }
            2 => {
                let (lit, dist) = dynamic_tables(&mut bits)?;
                codes(&mut bits, &mut out, &lit, &dist, max_out)?;
            }
            _ => return Err(InflateError::Malformed),
        }
        if last {
            return Ok((out, bits.consumed()));
        }
    }
}

/// Inflates a raw DEFLATE stream of at most `max_out` bytes.
pub fn inflate_raw(data: &[u8], max_out: usize) -> Result<Vec<u8>> {
    inflate_raw_counted(data, max_out).map(|(out, _)| out)
}

/// Inflates a zlib stream (PNG `zTXt` / `iTXt`), checking its Adler-32.
pub fn zlib_decompress(data: &[u8], max_out: usize) -> Result<Vec<u8>> {
    let [cmf, flg, ..] = *data else { return Err(InflateError::Truncated) };
    if cmf & 0x0f != 8 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 || flg & 0x20 != 0 {
        return Err(InflateError::Malformed);
    }
    let (out, used) = inflate_raw_counted(&data[2..], max_out)?;
    if let Some(sum) = data.get(2 + used..2 + used + 4)
        && u32::from_be_bytes([sum[0], sum[1], sum[2], sum[3]]) != adler32(&out)
    {
        return Err(InflateError::Checksum);
    }
    Ok(out)
}

/// Inflates a gzip member (NovelAI's `stealth_pngcomp`), checking its CRC-32 and length.
pub fn gunzip(data: &[u8], max_out: usize) -> Result<Vec<u8>> {
    if data.len() < 18 {
        return Err(InflateError::Truncated);
    }
    if data[0] != 0x1f || data[1] != 0x8b || data[2] != 8 {
        return Err(InflateError::Malformed);
    }
    let flags = data[3];
    let mut at = 10;
    if flags & 0x04 != 0 {
        let extra = data.get(at..at + 2).ok_or(InflateError::Truncated)?;
        at += 2 + usize::from(u16::from_le_bytes([extra[0], extra[1]]));
    }
    for flag in [0x08, 0x10] {
        // the file name and the comment, NUL-terminated
        if flags & flag != 0 {
            let rest = data.get(at..).ok_or(InflateError::Truncated)?;
            at += rest.iter().position(|&b| b == 0).ok_or(InflateError::Truncated)? + 1;
        }
    }
    if flags & 0x02 != 0 {
        at += 2;
    }
    let body = data.get(at..).ok_or(InflateError::Truncated)?;
    let (out, used) = inflate_raw_counted(body, max_out)?;
    if let Some(tail) = body.get(used..used + 8) {
        let crc = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
        let size = u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]);
        if crc != crc32(&out) || size != out.len() as u32 {
            return Err(InflateError::Checksum);
        }
    }
    Ok(out)
}

pub fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}

/// CRC-32 (IEEE, as gzip and PNG use it).
pub fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, entry) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *entry = c;
        }
        t
    });
    !data.iter().fold(!0u32, |c, &b| table[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8))
}

/// Wraps `data` in a gzip member made of stored (uncompressed) DEFLATE blocks: what the tests
/// and `iv` use to build stealth payloads without a compressor.
pub fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let mut chunks = data.chunks(65535).peekable();
    if chunks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        out.push(u8::from(chunks.peek().is_none()));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_match_their_reference_values() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn fixed_huffman_stream_with_back_references() {
        // `printf 'hello hello hello hello' | gzip -9n` (fixed Huffman codes, back references)
        let gz = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40,
            0x27, 0x01, 0xe3, 0x51, 0x3d, 0x8d, 0x17, 0x00, 0x00, 0x00,
        ];
        assert_eq!(gunzip(&gz, 1 << 20).unwrap(), b"hello hello hello hello");
        // the same body in a zlib wrapper
        let mut z = vec![0x78, 0xda];
        z.extend_from_slice(&gz[10..gz.len() - 8]);
        z.extend_from_slice(&adler32(b"hello hello hello hello").to_be_bytes());
        assert_eq!(zlib_decompress(&z, 1 << 20).unwrap(), b"hello hello hello hello");
        assert_eq!(gunzip(&gz, 5), Err(InflateError::TooLarge));
        let mut bad = gz;
        bad[gz.len() - 8] ^= 1;
        assert_eq!(gunzip(&bad, 1 << 20), Err(InflateError::Checksum));
    }

    #[test]
    fn dynamic_huffman_stream() {
        // Python: zlib.compressobj(9, DEFLATED, -15) of a NovelAI-like JSON line (block type 2)
        let hex = "158a5b0a80201000afb2ecb71f692feb36964b08da8a1a11d1ddd3bf19665e8c89432cb802cac3252f20b36701c1e442\
                   293ada0905e0b5b7c3f39d280bd88c05739ac2e169b19e31d7ae7413225b59aa7e18a7592fddf703";
        let raw: Vec<u8> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
        let expected =
            br#"{"prompt": "1girl, solo, masterpiece", "uc": "lowres, bad anatomy", "steps": 28, "seed": 1234567890}"#;
        assert_eq!(inflate_raw(&raw, 1 << 20).unwrap(), expected);
    }

    #[test]
    fn stored_blocks_round_trip_and_damage_is_reported() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let gz = gzip_stored(&data);
        assert_eq!(gunzip(&gz, 1 << 20).unwrap(), data);
        assert_eq!(gunzip(&gzip_stored(b""), 16).unwrap(), b"");
        assert_eq!(gunzip(&gz[..gz.len() / 2], 1 << 20), Err(InflateError::Truncated));
        assert_eq!(gunzip(b"not gzip at all, really", 1 << 20), Err(InflateError::Malformed));
        assert!(zlib_decompress(b"\x78\x9c\xff\xff\xff", 100).is_err());
        assert!(inflate_raw(&[0xff; 64], 1 << 20).is_err());
        assert!(inflate_raw(&[], 10).is_err());
    }
}

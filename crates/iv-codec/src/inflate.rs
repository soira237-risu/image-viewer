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
    bit: u64,
    bits: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, bit: 0, bits: 0 }
    }

    fn fill(&mut self, n: u32) -> Result<()> {
        while self.bits < n {
            let avail = self.data.len() - self.pos;
            if avail >= 8 && self.bits <= 56 {
                let word = u64::from_le_bytes(self.data[self.pos..self.pos + 8].try_into().unwrap());
                let take = (((64 - self.bits) / 8) as usize).min(avail);
                let mask = if take == 8 { u64::MAX } else { (1u64 << (take * 8)) - 1 };
                self.bit |= (word & mask) << self.bits;
                self.bits += (take * 8) as u32;
                self.pos += take;
            } else {
                let byte = *self.data.get(self.pos).ok_or(InflateError::Truncated)?;
                self.pos += 1;
                self.bit |= u64::from(byte) << self.bits;
                self.bits += 8;
            }
        }
        Ok(())
    }

    fn try_fill(&mut self, n: u32) -> bool {
        self.fill(n).is_ok()
    }

    fn need(&mut self, n: u32) -> Result<u32> {
        if self.bits < n {
            self.fill(n)?;
        }
        let mask = if n == 0 { 0 } else { (1u64 << n) - 1 };
        let v = (self.bit & mask) as u32;
        self.bit >>= n;
        self.bits -= n;
        Ok(v)
    }

    /// Drops the bits left in the current byte (before a stored block).
    fn align(&mut self) {
        // whole bytes still sitting in the prefetch buffer were not consumed
        self.pos -= (self.bits / 8) as usize;
        self.bit = 0;
        self.bits = 0;
    }

    /// Bytes of input used so far (whole bytes, the partly used one included).
    fn consumed(&self) -> usize {
        self.pos - (self.bits / 8) as usize
    }
}

/// A canonical Huffman code: how many codes of each length, and the symbols in code order.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
    /// 9-bit fast lookup: `(length << 16) | symbol`, indexed by the next 9 bits of the stream
    /// (bit 0 is the next bit). Zero means the code is longer than 9 bits or invalid.
    table: [u32; 512],
}

fn reverse_bits(mut v: u32, len: usize) -> u32 {
    let mut r = 0u32;
    for _ in 0..len {
        r = r << 1 | (v & 1);
        v >>= 1;
    }
    r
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
        let mut table = [0u32; 512];
        let mut code = 0u32;
        let mut index = 0usize;
        for (len, &count) in counts.iter().enumerate().skip(1) {
            for _ in 0..count {
                let sym = symbols[index];
                index += 1;
                if len <= 9 {
                    let rev = reverse_bits(code, len) as usize;
                    let step = 1usize << len;
                    let entry = ((len as u32) << 16) | u32::from(sym);
                    let mut at = rev;
                    while at < 512 {
                        table[at] = entry;
                        at += step;
                    }
                }
                code += 1;
            }
            code <<= 1;
        }
        Ok(Self { counts, symbols, table })
    }

    fn decode(&self, bits: &mut Bits<'_>) -> Result<u16> {
        if bits.bits < 9 {
            bits.try_fill(9);
        }
        if bits.bits >= 9 {
            let entry = self.table[(bits.bit & 0x1ff) as usize];
            if entry != 0 {
                let len = entry >> 16;
                bits.bit >>= len;
                bits.bits -= len;
                return Ok((entry & 0xffff) as u16);
            }
        }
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

fn codes(bits: &mut Bits<'_>, out: &mut Vec<u8>, lit: &Huffman, dist: &Huffman, max_out: usize) -> Result<()> {
    loop {
        let sym = lit.decode(bits)?;
        match sym {
            0..=255 => {
                if out.len() >= max_out {
                    return Err(InflateError::TooLarge);
                }
                out.push(sym as u8);
            }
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
                if distance == 1 {
                    let byte = out[start];
                    out.resize(out.len() + len, byte);
                } else if distance >= len {
                    out.extend_from_within(start..start + len);
                } else {
                    let target = out.len() + len;
                    while out.len() < target {
                        let take = (out.len() - start).min(target - out.len());
                        out.extend_from_within(start..start + take);
                    }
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
        let (blocks, rest) = chunk.as_chunks::<16>();
        for block in blocks {
            let mut sum = 0u32;
            let mut weighted = 0u32;
            for (i, &byte) in block.iter().enumerate() {
                let v = u32::from(byte);
                sum += v;
                weighted += (16 - i as u32) * v;
            }
            b += 16 * a + weighted;
            a += sum;
        }
        for &byte in rest {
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
    static TABLE: std::sync::OnceLock<[[u32; 256]; 8]> = std::sync::OnceLock::new();
    let tables = TABLE.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for (i, entry) in t[0].iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *entry = c;
        }
        for k in 1..8 {
            for i in 0..256 {
                let prev = t[k - 1][i];
                t[k][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            }
        }
        t
    });
    let mut c = !0u32;
    let (chunks, rest) = data.as_chunks::<8>();
    for chunk in chunks {
        let lo = u32::from_le_bytes(chunk[..4].try_into().unwrap()) ^ c;
        let hi = u32::from_le_bytes(chunk[4..].try_into().unwrap());
        c = tables[7][(lo & 0xff) as usize]
            ^ tables[6][((lo >> 8) & 0xff) as usize]
            ^ tables[5][((lo >> 16) & 0xff) as usize]
            ^ tables[4][(lo >> 24) as usize]
            ^ tables[3][(hi & 0xff) as usize]
            ^ tables[2][((hi >> 8) & 0xff) as usize]
            ^ tables[1][((hi >> 16) & 0xff) as usize]
            ^ tables[0][(hi >> 24) as usize];
    }
    for &byte in rest {
        c = tables[0][((c ^ u32::from(byte)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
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
        let n = gz.len();
        let mut bad = gz;
        bad[n - 8] ^= 1;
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

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    const DYN_LONG: &str = "edfd0190244992244922b16864f5dcffffffffffffffffffffffffffffffffffffffffffffffffffff7fcdc7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffb7ffefff7ffffffffffffffffffff19462db1a8e7dcfdfffffffffffffffffaf3fbdd3fd56ffffbfe3dfffb3dbf0f";

    #[test]
    fn long_huffman_codes_and_overlapping_copies_are_exact() {
        // A dynamic block whose used literal/length codes are 7, 8, 9, 10, 11, 12, 14 and
        // 15 bits long; tokens exercise RLE (dist 1), dist < len and dist >= len copies.
        let raw = hex(DYN_LONG);
        let mut expected = vec![b'A'];
        for _ in 0..5 {
            let b = *expected.last().unwrap();
            expected.push(b);
        }
        expected.extend_from_slice(b"BC");
        for _ in 0..10 {
            let b = expected[expected.len() - 4];
            expected.push(b);
        }
        expected.push(b'D');
        for _ in 0..258 {
            let b = expected[expected.len() - 4];
            expected.push(b);
        }
        for _ in 0..258 {
            let b = *expected.last().unwrap();
            expected.push(b);
        }
        assert_eq!(inflate_raw(&raw, 1 << 20).unwrap(), expected);
        assert_eq!(inflate_raw(&raw, expected.len()).unwrap(), expected);
        assert_eq!(inflate_raw(&raw, expected.len() - 1), Err(InflateError::TooLarge));
        // zlib and gzip wrappers around the same block
        let mut z = vec![0x78, 0x9c];
        z.extend_from_slice(&raw);
        z.extend_from_slice(&adler32(&expected).to_be_bytes());
        assert_eq!(zlib_decompress(&z, 1 << 20).unwrap(), expected);
        let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        gz.extend_from_slice(&raw);
        gz.extend_from_slice(&crc32(&expected).to_le_bytes());
        gz.extend_from_slice(&(expected.len() as u32).to_le_bytes());
        assert_eq!(gunzip(&gz, 1 << 20).unwrap(), expected);
        let n = gz.len();
        let mut bad = gz;
        bad[n - 8] ^= 1;
        assert_eq!(gunzip(&bad, 1 << 20), Err(InflateError::Checksum));
        let mut bad = z;
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert_eq!(zlib_decompress(&bad, 1 << 20), Err(InflateError::Checksum));
    }

    #[test]
    fn stored_block_after_non_byte_aligned_fixed_block() {
        // Fixed block with one literal 'A' and its end-of-block, then a byte-aligned stored
        // final block "hello": checks that prefetched bits are rewound before the stored body.
        let raw = hex("7204040500faff68656c6c6f");
        assert_eq!(inflate_raw(&raw, 100).unwrap(), b"Ahello");
        assert_eq!(inflate_raw(&raw, 6).unwrap(), b"Ahello");
        assert_eq!(inflate_raw(&raw, 5), Err(InflateError::TooLarge));
    }

    #[test]
    fn compressed_patterns_and_limits_are_exact() {
        let rle = hex("78daedc1010d000000c2a0acef5fc21c6e40010000000000000000c0bf019fbbcde3");
        assert_eq!(zlib_decompress(&rle, 10_000).unwrap(), vec![b'a'; 10_000]);
        assert_eq!(zlib_decompress(&rle, 9_999), Err(InflateError::TooLarge));
        let overlap = hex("78daedc4470d0000080430adc7f06f011d24eda3a99e8d2449922449922449922449922449bf3bb3151c12");
        assert_eq!(zlib_decompress(&overlap, 10_000).unwrap(), b"abcde".repeat(2000));
        assert_eq!(zlib_decompress(&overlap, 9_999), Err(InflateError::TooLarge));
        let mixed = hex(
            "78daedc8d10980201400c055de044de3048651088942e4f84ee1dfdde7a5bb44ff9eb3461eed7fe36af38824a594524a29a594524a29a594524ab9271735bea625",
        );
        assert_eq!(zlib_decompress(&mixed, 6300).unwrap(), b"The quick brown fox. ".repeat(300));
        assert_eq!(zlib_decompress(&mixed, 6299), Err(InflateError::TooLarge));
        // a bomb: 100 KB of zeros-ish output from 121 bytes must not allocate past max_out
        let bomb = hex(
            "78daedc13101000000c2a0aceb5fc21a1e4001000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000af0679660b4d",
        );
        assert_eq!(zlib_decompress(&bomb, 100_000).unwrap(), vec![b'a'; 100_000]);
        assert_eq!(zlib_decompress(&bomb, 99_999), Err(InflateError::TooLarge));
        assert_eq!(zlib_decompress(&bomb, 0), Err(InflateError::TooLarge));
        // the same block in gzip form, with the length trailer checked
        let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        gz.extend_from_slice(&bomb[2..bomb.len() - 4]);
        gz.extend_from_slice(&crc32(&vec![b'a'; 100_000]).to_le_bytes());
        gz.extend_from_slice(&100_000u32.to_le_bytes());
        assert_eq!(gunzip(&gz, 100_000).unwrap(), vec![b'a'; 100_000]);
        assert_eq!(gunzip(&gz, 99_999), Err(InflateError::TooLarge));
        let mut wrong_size = gz.clone();
        let n = wrong_size.len();
        wrong_size[n - 1] ^= 1;
        assert_eq!(gunzip(&wrong_size, 100_000), Err(InflateError::Checksum));
    }

    #[test]
    fn reports_exact_error_variants() {
        // malformed streams: fixed symbol 286, distance past the start, stored length mismatch,
        // block type 3, over-subscribed dynamic literal tree
        let malformed = [
            "1b03",
            "73044200",
            "010500000068656c6c6f",
            "07",
            "05c001040000000090030000000000000000000000000000000000000000000000000000000000000000",
        ];
        for h in malformed {
            assert_eq!(inflate_raw(&hex(h), 1 << 20), Err(InflateError::Malformed), "{h}");
        }
        // truncated in the middle of a fixed block, a dynamic block, a stored header/body
        assert_eq!(inflate_raw(&hex("1b"), 100), Err(InflateError::Truncated));
        assert_eq!(inflate_raw(&hex("72040001"), 100), Err(InflateError::Truncated));
        assert_eq!(inflate_raw(&hex("010500"), 100), Err(InflateError::Truncated));
        let dyn_long = hex(DYN_LONG);
        assert_eq!(inflate_raw(&dyn_long[..dyn_long.len() / 2], 1 << 20), Err(InflateError::Truncated));
        assert_eq!(inflate_raw(&[], 10), Err(InflateError::Truncated));
        assert_eq!(zlib_decompress(&[0x78], 10), Err(InflateError::Truncated));
        assert_eq!(zlib_decompress(&[0x79, 0x00], 10), Err(InflateError::Malformed));
        assert_eq!(zlib_decompress(&[0x78, 0xbb], 10), Err(InflateError::Malformed));
        assert_eq!(gunzip(&[0x1f, 0x8b, 8, 0], 10), Err(InflateError::Truncated));
    }

    #[test]
    fn checksums_match_bytewise_reference_on_all_tail_lengths() {
        let table = |b: u8| {
            let mut c = u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            c
        };
        let reference_crc = |data: &[u8]| {
            let mut c = !0u32;
            for &b in data {
                c = table((c ^ u32::from(b)) as u8) ^ (c >> 8);
            }
            !c
        };
        let reference_adler = |data: &[u8]| {
            let (mut a, mut b) = (1u32, 0u32);
            for &x in data {
                a = (a + u32::from(x)) % 65521;
                b = (b + a) % 65521;
            }
            b << 16 | a
        };
        let data: Vec<u8> = (0..12_345u32).map(|i| (i * 131 + 17) as u8).collect();
        for len in 0..=data.len().min(40) {
            assert_eq!(crc32(&data[..len]), reference_crc(&data[..len]), "crc len {len}");
            assert_eq!(adler32(&data[..len]), reference_adler(&data[..len]), "adler len {len}");
        }
        for len in [255, 256, 257, 5551, 5552, 5553, 11_000, 12_345] {
            assert_eq!(crc32(&data[..len]), reference_crc(&data[..len]), "crc len {len}");
            assert_eq!(adler32(&data[..len]), reference_adler(&data[..len]), "adler len {len}");
        }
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

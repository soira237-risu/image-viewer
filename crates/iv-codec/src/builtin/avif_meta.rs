//! Streaming header reader for AVIF: walks the top-level ISOBMFF boxes with `Read + Seek`,
//! reading only `ftyp`, `meta` (capped) and a small prefix of the primary item's `iloc` extent.
//! Anything unusual falls back to `avif_parse::read_avif` so valid files cannot regress.

use std::fmt;
use std::io::{Cursor, Read, Seek, SeekFrom, Take};

use iv_core::{Source, SourceReader};

use super::heif::ItemProperties;

pub(crate) const META_CAP: u64 = 16 * 1024 * 1024;
pub(crate) const ITEM_PREFIX_CAP: usize = 64 * 1024;
const FTYP_CAP: u64 = 1024 * 1024;
const MAX_ILOC_ITEMS: u64 = 65535;
const MAX_EXTENTS: u64 = 1_000_000;

#[derive(Debug)]
pub(crate) enum HdrError {
    Eof,
    Invalid(&'static str),
    Unsupported(&'static str),
    Io(std::io::Error),
}

impl fmt::Display for HdrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Eof => f.write_str("EOF"),
            Self::Invalid(s) | Self::Unsupported(s) => f.write_str(s),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl From<std::io::Error> for HdrError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::UnexpectedEof { Self::Eof } else { Self::Io(e) }
    }
}

type HResult<T> = Result<T, HdrError>;

#[derive(Clone, Copy)]
struct BoxHeader {
    name: [u8; 4],
    size: u64,
    offset: u64,
}

struct BmffBox<T> {
    head: BoxHeader,
    content: Take<T>,
}

impl<T: Read> Read for BmffBox<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.content.read(buf)
    }
}

impl<T: Read> BmffBox<T> {
    fn bytes_left(&self) -> u64 {
        self.content.limit()
    }
    fn box_iter(&mut self) -> BoxIter<&mut Self> {
        BoxIter { src: self }
    }
}

struct BoxIter<T> {
    src: T,
}

impl<T: Read> BoxIter<T> {
    fn next_box(&mut self) -> HResult<Option<BmffBox<&mut T>>> {
        match read_box_header(&mut self.src) {
            Ok(h) => Ok(Some(BmffBox { head: h, content: self.src.by_ref().take(h.size - h.offset) })),
            Err(HdrError::Eof) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn read_byte<T: Read>(src: &mut T) -> HResult<u8> {
    let mut b = [0u8; 1];
    src.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u16<T: Read>(src: &mut T) -> HResult<u16> {
    let mut b = [0u8; 2];
    src.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

fn read_u32<T: Read>(src: &mut T) -> HResult<u32> {
    let mut b = [0u8; 4];
    src.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn read_u64<T: Read>(src: &mut T) -> HResult<u64> {
    let mut b = [0u8; 8];
    src.read_exact(&mut b)?;
    Ok(u64::from_be_bytes(b))
}

fn read_fourcc<T: Read>(src: &mut T) -> HResult<[u8; 4]> {
    let mut b = [0u8; 4];
    src.read_exact(&mut b)?;
    Ok(b)
}

fn read_box_header<T: Read>(src: &mut T) -> HResult<BoxHeader> {
    let size32 = read_u32(src)?;
    let name = read_fourcc(src)?;
    let size = match size32 {
        0 => return Err(HdrError::Unsupported("unknown sized box")),
        1 => {
            let size64 = read_u64(src)?;
            if size64 < 16 {
                return Err(HdrError::Invalid("malformed wide size"));
            }
            size64
        }
        n => {
            if u64::from(n) < 8 {
                return Err(HdrError::Invalid("malformed size"));
            }
            u64::from(n)
        }
    };
    let mut offset = if size32 == 1 { 16 } else { 8 };
    if name == *b"uuid" && size >= offset + 16 {
        let mut buf = [0u8; 16];
        let mut got = 0;
        while got < 16 {
            match src.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(HdrError::from(e)),
            }
        }
        offset += got as u64;
    }
    if offset > size {
        return Err(HdrError::Invalid("header offset > size"));
    }
    Ok(BoxHeader { name, size, offset })
}

fn skip<T: Read>(src: &mut T, bytes: u64) -> HResult<()> {
    std::io::copy(&mut src.take(bytes), &mut std::io::sink())?;
    Ok(())
}

fn skip_box_content<T: Read>(src: &mut BmffBox<T>) -> HResult<()> {
    let to_skip = src.head.size.checked_sub(src.head.offset).ok_or(HdrError::Invalid("header offset > size"))?;
    skip(src, to_skip)
}

fn skip_box_remain<T: Read>(src: &mut BmffBox<T>) -> HResult<()> {
    let remain = src.bytes_left();
    skip(src, remain)
}

fn read_box_to_vec<T: Read>(src: &mut BmffBox<T>) -> HResult<Vec<u8>> {
    let mut v = Vec::new();
    src.content.read_to_end(&mut v)?;
    Ok(v)
}

fn check_parser_state<T>(content: &Take<T>) -> HResult<()> {
    if content.limit() == 0 { Ok(()) } else { Err(HdrError::Invalid("unread box content or bad parser sync")) }
}

fn fullbox_extra<T: Read>(src: &mut T) -> HResult<(u8, u32)> {
    let version = read_byte(src)?;
    let f0 = read_byte(src)?;
    let f1 = read_byte(src)?;
    let f2 = read_byte(src)?;
    Ok((version, u32::from(f0) << 16 | u32::from(f1) << 8 | u32::from(f2)))
}

fn fullbox_version_no_flags<T: Read>(src: &mut T) -> HResult<u8> {
    let (version, flags) = fullbox_extra(src)?;
    if flags != 0 {
        return Err(HdrError::Unsupported("expected flags to be 0"));
    }
    Ok(version)
}

#[derive(Debug, Clone)]
pub(crate) struct MetaFacts {
    pub has_alpha: bool,
    pub props: ItemProperties,
}

pub(crate) struct ProbeData {
    pub facts: MetaFacts,
    pub primary: Vec<u8>,
    pub primary_total: u64,
}

pub(crate) struct SliceData {
    pub facts: MetaFacts,
    pub primary: (usize, usize),
}

pub(crate) enum Fast<T> {
    Found(T),
    Fallback,
}

#[derive(Debug, Clone)]
struct ItemInfo {
    item_id: u32,
    item_type: [u8; 4],
}

#[derive(Debug, Clone)]
struct ItemReference {
    item_type: [u8; 4],
    from: u32,
    to: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ExtentRange {
    WithLength { start: u64, end: u64 },
    ToEnd { start: u64 },
}

impl ExtentRange {
    fn start(self) -> u64 {
        match self {
            Self::WithLength { start, .. } | Self::ToEnd { start } => start,
        }
    }
}

#[derive(Debug, Clone)]
struct IlocItem {
    item_id: u32,
    construction_method: u8,
    extents: Vec<ExtentRange>,
}

#[derive(Debug, Clone)]
enum Property {
    AuxiliaryType(Vec<u8>),
    Other,
    Unsupported,
}

struct MetaInfo {
    primary_item_id: u32,
    iloc_items: Vec<IlocItem>,
    item_references: Vec<ItemReference>,
    associated_aux: Vec<(u32, Vec<u8>)>,
}

fn parse_meta_payload(payload: &[u8]) -> HResult<MetaInfo> {
    let mut cur = Cursor::new(payload);
    let content = (&mut cur).take(payload.len() as u64);
    let mut meta_box =
        BmffBox { head: BoxHeader { name: *b"meta", size: payload.len() as u64 + 8, offset: 8 }, content };
    let info = read_avif_meta(&mut meta_box)?;
    check_parser_state(&meta_box.content)?;
    Ok(info)
}

fn read_avif_meta<T: Read>(src: &mut BmffBox<T>) -> HResult<MetaInfo> {
    let version = fullbox_version_no_flags(src)?;
    if version != 0 {
        return Err(HdrError::Unsupported("unsupported meta version"));
    }
    let mut primary_item_id = None;
    let mut item_infos = None;
    let mut iloc_items = None;
    let mut item_references = Vec::new();
    let mut associated_aux = Vec::new();
    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        match &b.head.name {
            b"iinf" => {
                if item_infos.is_some() {
                    return Err(HdrError::Invalid(
                        "There should be zero or one iinf boxes per ISO 14496-12:2015 \u{a7} 8.11.6.1",
                    ));
                }
                item_infos = Some(read_iinf(&mut b)?);
            }
            b"iloc" => {
                if iloc_items.is_some() {
                    return Err(HdrError::Invalid(
                        "There should be zero or one iloc boxes per ISO 14496-12:2015 \u{a7} 8.11.3.1",
                    ));
                }
                iloc_items = Some(read_iloc(&mut b)?);
            }
            b"pitm" => {
                if primary_item_id.is_some() {
                    return Err(HdrError::Invalid(
                        "There should be zero or one iloc boxes per ISO 14496-12:2015 \u{a7} 8.11.4.1",
                    ));
                }
                primary_item_id = Some(read_pitm(&mut b)?);
            }
            b"iref" => read_iref(&mut b, &mut item_references)?,
            b"iprp" => read_iprp(&mut b, &mut associated_aux)?,
            _ => skip_box_content(&mut b)?,
        }
        check_parser_state(&b.content)?;
    }
    let primary_item_id = primary_item_id.ok_or(HdrError::Invalid("Required pitm box not present in meta box"))?;
    let item_infos = item_infos.ok_or(HdrError::Invalid("iinf missing"))?;
    if let Some(info) = item_infos.iter().find(|x| x.item_id == primary_item_id) {
        if info.item_type != *b"av01" {
            if info.item_type == *b"grid" {
                return Err(HdrError::Unsupported("Grid-based AVIF collage is not supported"));
            }
            return Err(HdrError::Invalid("primary_item_id type is not av01"));
        }
    } else {
        return Err(HdrError::Invalid("primary_item_id not present in iinf box"));
    }
    let iloc_items = iloc_items.ok_or(HdrError::Invalid("iloc missing"))?;
    Ok(MetaInfo { primary_item_id, iloc_items, item_references, associated_aux })
}

fn read_pitm<T: Read>(src: &mut BmffBox<T>) -> HResult<u32> {
    let version = fullbox_version_no_flags(src)?;
    match version {
        0 => read_u16(src).map(u32::from),
        1 => read_u32(src),
        _ => Err(HdrError::Unsupported("unsupported pitm version")),
    }
}

fn read_iinf<T: Read>(src: &mut BmffBox<T>) -> HResult<Vec<ItemInfo>> {
    let version = fullbox_version_no_flags(src)?;
    match version {
        0 | 1 => {}
        _ => return Err(HdrError::Unsupported("unsupported iinf version")),
    }
    if version == 0 {
        read_u16(src)?;
    } else {
        read_u32(src)?;
    }
    let mut infos = Vec::new();
    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        if b.head.name != *b"infe" {
            return Err(HdrError::Invalid("iinf box should contain only infe boxes"));
        }
        infos.push(read_infe(&mut b)?);
        check_parser_state(&b.content)?;
    }
    Ok(infos)
}

fn read_infe<T: Read>(src: &mut BmffBox<T>) -> HResult<ItemInfo> {
    let (version, _) = fullbox_extra(src)?;
    let item_id = match version {
        2 => u32::from(read_u16(src)?),
        3 => read_u32(src)?,
        _ => return Err(HdrError::Unsupported("unsupported version in 'infe' box")),
    };
    if read_u16(src)? != 0 {
        return Err(HdrError::Unsupported("protected items (infe.item_protection_index != 0) are not supported"));
    }
    let item_type = read_fourcc(src)?;
    skip_box_remain(src)?;
    Ok(ItemInfo { item_id, item_type })
}

fn read_iref<T: Read>(src: &mut BmffBox<T>, out: &mut Vec<ItemReference>) -> HResult<()> {
    let version = fullbox_version_no_flags(src)?;
    if version > 1 {
        return Err(HdrError::Unsupported("iref version"));
    }
    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        let item_type = b.head.name;
        let from = if version == 0 { u32::from(read_u16(&mut b)?) } else { read_u32(&mut b)? };
        let count = read_u16(&mut b)?;
        for _ in 0..count {
            let to = if version == 0 { u32::from(read_u16(&mut b)?) } else { read_u32(&mut b)? };
            if from == to {
                return Err(HdrError::Invalid("from_item_id and to_item_id must be different"));
            }
            out.push(ItemReference { item_type, from, to });
        }
        check_parser_state(&b.content)?;
    }
    Ok(())
}

struct FieldSize(u8);

impl FieldSize {
    fn from_nibble(v: u8) -> HResult<Self> {
        match v {
            0 | 4 | 8 => Ok(Self(v)),
            _ => Err(HdrError::Invalid("value must be in the set {0, 4, 8}")),
        }
    }
}

struct SliceReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> SliceReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn take(&mut self, n: usize) -> HResult<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(HdrError::Eof)?;
        let s = self.data.get(self.pos..end).ok_or(HdrError::Eof)?;
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> HResult<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> HResult<u16> {
        let s = self.take(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> HResult<u32> {
        let s = self.take(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn uint(&mut self, size: &FieldSize) -> HResult<u64> {
        Ok(match size.0 {
            0 => 0,
            4 => u64::from(self.u32()?),
            _ => {
                let s = self.take(8)?;
                u64::from_be_bytes(s.try_into().unwrap())
            }
        })
    }
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
}

fn read_iloc<T: Read>(src: &mut BmffBox<T>) -> HResult<Vec<IlocItem>> {
    let version = fullbox_version_no_flags(src)?;
    if version > 2 {
        return Err(HdrError::Unsupported("unsupported version in 'iloc' box"));
    }
    let data = read_box_to_vec(src)?;
    let mut r = SliceReader::new(&data);
    let b0 = r.u8()?;
    let offset_size = FieldSize::from_nibble(b0 >> 4)?;
    let length_size = FieldSize::from_nibble(b0 & 15)?;
    let b1 = r.u8()?;
    let base_size = FieldSize::from_nibble(b1 >> 4)?;
    let index_size = if version >= 1 { Some(FieldSize::from_nibble(b1 & 15)?) } else { None };
    let item_count = if version < 2 { u64::from(r.u16()?) } else { u64::from(r.u32()?) };
    if item_count > MAX_ILOC_ITEMS {
        return Err(HdrError::Invalid("invalid iloc size"));
    }
    let mut items = Vec::new();
    let mut total_extents = 0u64;
    for _ in 0..item_count {
        let item_id = if version < 2 { u32::from(r.u16()?) } else { r.u32()? };
        let construction_method = if version == 0 { 0 } else { (r.u16()? & 15) as u8 };
        if construction_method > 2 {
            return Err(HdrError::Invalid(
                "construction_method is taken from the set 0, 1 or 2 per ISO 14496-12:2015 \u{a7} 8.11.3.3",
            ));
        }
        if construction_method == 2 {
            return Err(HdrError::Unsupported("construction_method 'item_offset' is not supported"));
        }
        if r.u16()? != 0 {
            return Err(HdrError::Unsupported(
                "external file references (iloc.data_reference_index != 0) are not supported",
            ));
        }
        let base_offset = r.uint(&base_size)?;
        let extent_count = r.u16()?;
        if extent_count < 1 {
            return Err(HdrError::Invalid(
                "extent_count must have a value 1 or greater per ISO 14496-12:2015 \u{a7} 8.11.3.3",
            ));
        }
        total_extents += u64::from(extent_count);
        if total_extents > MAX_EXTENTS {
            return Err(HdrError::Invalid("invalid iloc size"));
        }
        let mut extents = Vec::new();
        for _ in 0..extent_count {
            if let Some(idx) = &index_size {
                r.uint(idx)?;
            }
            let offset = r.uint(&offset_size)?;
            let length = r.uint(&length_size)?;
            let start = base_offset.checked_add(offset).ok_or(HdrError::Invalid("offset calculation overflow"))?;
            let extent = if length == 0 {
                ExtentRange::ToEnd { start }
            } else {
                let end = start.checked_add(length).ok_or(HdrError::Invalid("end calculation overflow"))?;
                ExtentRange::WithLength { start, end }
            };
            extents.push(extent);
        }
        items.push(IlocItem { item_id, construction_method, extents });
    }
    if r.remaining() != 0 {
        return Err(HdrError::Invalid("invalid iloc size"));
    }
    Ok(items)
}

fn read_iprp<T: Read>(src: &mut BmffBox<T>, out: &mut Vec<(u32, Vec<u8>)>) -> HResult<()> {
    let mut properties: Vec<Property> = Vec::new();
    let mut associations: Vec<(u32, u16)> = Vec::new();
    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        match &b.head.name {
            b"ipco" => properties = read_ipco(&mut b)?,
            b"ipma" => associations = read_ipma(&mut b)?,
            _ => return Err(HdrError::Invalid("unexpected ipco child")),
        }
    }
    for (item_id, index) in associations {
        let idx = match index {
            0 => continue,
            x => usize::from(x) - 1,
        };
        if let Some(Property::AuxiliaryType(data)) = properties.get(idx) {
            out.push((item_id, data.clone()));
        }
    }
    Ok(())
}

fn read_ipma<T: Read>(src: &mut BmffBox<T>) -> HResult<Vec<(u32, u16)>> {
    let (version, flags) = fullbox_extra(src)?;
    let count = read_u32(src)?;
    let mut out = Vec::new();
    for _ in 0..count {
        let item_id = if version == 0 { u32::from(read_u16(src)?) } else { read_u32(src)? };
        let assoc_count = read_byte(src)?;
        for _ in 0..assoc_count {
            let mut b = [0u8; 2];
            let n = if flags & 1 != 0 { 2 } else { 1 };
            src.read_exact(&mut b[..n])?;
            let index = if n == 2 { u16::from_be_bytes(b) & 0x7fff } else { u16::from(b[0] & 0x7f) };
            out.push((item_id, index));
        }
    }
    Ok(out)
}

fn read_ipco<T: Read>(src: &mut BmffBox<T>) -> HResult<Vec<Property>> {
    let mut properties = Vec::new();
    let mut iter = src.box_iter();
    while let Some(mut b) = iter.next_box()? {
        properties.push(match &b.head.name {
            b"pixi" => {
                let version = fullbox_version_no_flags(&mut b)?;
                if version != 0 {
                    return Err(HdrError::Unsupported("pixi version"));
                }
                let num_channels = usize::from(read_byte(&mut b)?);
                let mut channels = [0u8; 16];
                let n = num_channels.min(16);
                b.read_exact(&mut channels[..n]).map_err(|_| HdrError::Invalid("invalid num_channels"))?;
                check_parser_state(&b.content)?;
                Property::Other
            }
            b"auxC" => {
                let version = fullbox_version_no_flags(&mut b)?;
                if version != 0 {
                    return Err(HdrError::Unsupported("auxC version"));
                }
                Property::AuxiliaryType(read_box_to_vec(&mut b)?)
            }
            b"clli" => {
                let _ = read_u16(&mut b)?;
                let _ = read_u16(&mut b)?;
                skip_box_remain(&mut b)?;
                Property::Other
            }
            b"mdcv" => {
                let mut scratch = [0u8; 24];
                b.read_exact(&mut scratch)?;
                skip_box_remain(&mut b)?;
                Property::Other
            }
            _ => {
                skip_box_remain(&mut b)?;
                Property::Unsupported
            }
        });
    }
    Ok(properties)
}

struct Mdat {
    offset: u64,
    len: u64,
}

enum ItemLoc {
    Found(u64, u64),
    Missing,
    Fallback,
}

fn is_alpha_aux(data: &[u8]) -> bool {
    let aux_type = data.split(|&b| b == 0).next().unwrap_or(data);
    aux_type == b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"
}

fn alpha_item_id(meta: &MetaInfo) -> Option<u32> {
    meta.item_references
        .iter()
        .filter(|r| r.to == meta.primary_item_id && r.from != meta.primary_item_id && r.item_type == *b"auxl")
        .map(|r| r.from)
        .find(|id| meta.associated_aux.iter().any(|(i, d)| *i == *id && is_alpha_aux(d)))
}

fn locate_item(meta: &MetaInfo, mdats: &[Mdat], item_id: u32) -> HResult<ItemLoc> {
    let mut found: Option<&IlocItem> = None;
    for loc in meta.iloc_items.iter().filter(|l| l.item_id == item_id) {
        if found.is_some() {
            return Ok(ItemLoc::Fallback);
        }
        found = Some(loc);
    }
    let Some(loc) = found else {
        return Ok(ItemLoc::Missing);
    };
    if loc.construction_method != 0 {
        return Err(HdrError::Unsupported("unsupported construction_method"));
    }
    if loc.extents.len() != 1 {
        return Ok(ItemLoc::Fallback);
    }
    let extent = loc.extents[0];
    let start = extent.start();
    let mdat = mdats.iter().find(|m| m.offset <= start && start - m.offset < m.len);
    let Some(mdat) = mdat else {
        return Err(HdrError::Invalid("iloc contains an extent that is not in mdat"));
    };
    let start_off = start - mdat.offset;
    let remaining = mdat.len - start_off;
    let len = match extent {
        ExtentRange::WithLength { start, end } => {
            let len = end - start;
            if len > remaining {
                return Err(HdrError::Invalid("extent crosses box boundary"));
            }
            len
        }
        ExtentRange::ToEnd { .. } => remaining,
    };
    Ok(ItemLoc::Found(start, len))
}

fn meta_facts(meta_payload: &[u8]) -> HResult<(MetaInfo, MetaFacts)> {
    let meta = parse_meta_payload(meta_payload)?;
    let facts =
        MetaFacts { has_alpha: alpha_item_id(&meta).is_some(), props: ItemProperties::of_meta_payload(meta_payload) };
    Ok((meta, facts))
}

fn validate_ftyp(payload: &[u8]) -> HResult<()> {
    if payload.len() < 8 {
        return Err(HdrError::Eof);
    }
    if !(payload.len() - 8).is_multiple_of(4) {
        return Err(HdrError::Invalid("invalid ftyp size"));
    }
    let major = &payload[..4];
    if major != b"avif" {
        if major == b"avis" {
            return Err(HdrError::Unsupported("Animated AVIF is not supported. Please use real AV1 videos instead."));
        }
        return Err(HdrError::Invalid("ftyp must be 'avif'"));
    }
    Ok(())
}

struct StreamBox {
    kind: [u8; 4],
    payload_pos: u64,
    payload_len: u64,
}

struct StreamReader {
    r: SourceReader,
    pos: u64,
    len: u64,
}

impl StreamReader {
    fn read_full_or_eof(&mut self, buf: &mut [u8]) -> HResult<bool> {
        let mut got = 0;
        while got < buf.len() {
            match self.r.read(&mut buf[got..]) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    got += n;
                    self.pos += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(HdrError::Io(e)),
            }
        }
        Ok(true)
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> HResult<()> {
        if self.read_full_or_eof(buf)? { Ok(()) } else { Err(HdrError::Eof) }
    }

    fn next_box(&mut self) -> HResult<Option<StreamBox>> {
        let mut head = [0u8; 8];
        if !self.read_full_or_eof(&mut head)? {
            return Ok(None);
        }
        let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let kind = [head[4], head[5], head[6], head[7]];
        let mut header_len = 8u64;
        let size = match size32 {
            0 => return Err(HdrError::Unsupported("unknown sized box")),
            1 => {
                let mut ext = [0u8; 8];
                if !self.read_full_or_eof(&mut ext)? {
                    return Ok(None);
                }
                let size64 = u64::from_be_bytes(ext);
                if size64 < 16 {
                    return Err(HdrError::Invalid("malformed wide size"));
                }
                header_len = 16;
                size64
            }
            n => {
                if u64::from(n) < 8 {
                    return Err(HdrError::Invalid("malformed size"));
                }
                u64::from(n)
            }
        };
        if kind == *b"uuid" && size >= header_len + 16 {
            let mut uuid = [0u8; 16];
            self.read_exact(&mut uuid)?;
            header_len += 16;
        }
        Ok(Some(StreamBox { kind, payload_pos: self.pos, payload_len: size - header_len }))
    }

    fn skip_payload(&mut self, payload_len: u64) -> HResult<()> {
        let end = self.pos.checked_add(payload_len).ok_or(HdrError::Eof)?;
        if end > self.len {
            return Err(HdrError::Invalid("unread box content or bad parser sync"));
        }
        if payload_len <= 64 * 1024 {
            // Small payloads are usually already in the reader's buffer; consume them there
            // instead of discarding the buffer with a seek.
            let mut left = payload_len;
            let mut scratch = [0u8; 4096];
            while left > 0 {
                let n = left.min(scratch.len() as u64) as usize;
                self.read_exact(&mut scratch[..n])?;
                left -= n as u64;
            }
        } else {
            self.r.seek(SeekFrom::Start(end))?;
            self.pos = end;
        }
        Ok(())
    }

    fn read_payload(&mut self, payload_len: u64) -> HResult<Vec<u8>> {
        let n = usize::try_from(payload_len).map_err(|_| HdrError::Eof)?;
        if self.pos.checked_add(payload_len).is_none_or(|e| e > self.len) {
            return Err(HdrError::Eof);
        }
        let mut buf = vec![0u8; n];
        self.read_exact(&mut buf)?;
        Ok(buf)
    }
}

pub(crate) fn probe_fast(src: &Source) -> HResult<Fast<ProbeData>> {
    let len = src.len().map_err(|e| match e {
        iv_core::Error::Io(io) => HdrError::Io(io),
        other => HdrError::Io(std::io::Error::other(other.to_string())),
    })?;
    let reader = src.reader().map_err(|e| match e {
        iv_core::Error::Io(io) => HdrError::Io(io),
        other => HdrError::Io(std::io::Error::other(other.to_string())),
    })?;
    let mut sr = StreamReader { r: reader, pos: 0, len };
    let mut meta_payload: Option<Vec<u8>> = None;
    let mut mdats: Vec<Mdat> = Vec::new();
    let mut first = true;
    while let Some(b) = sr.next_box()? {
        if first {
            first = false;
            if b.kind != *b"ftyp" {
                return Err(HdrError::Invalid("'ftyp' box must occur first"));
            }
            if b.payload_pos.checked_add(b.payload_len).is_none_or(|e| e > len) {
                return Err(HdrError::Invalid("unread box content or bad parser sync"));
            }
            if b.payload_len > FTYP_CAP {
                return Ok(Fast::Fallback);
            }
            let p = sr.read_payload(b.payload_len)?;
            validate_ftyp(&p)?;
            continue;
        }
        match &b.kind {
            b"meta" => {
                if meta_payload.is_some() {
                    return Err(HdrError::Invalid(
                        "There should be zero or one meta boxes per ISO 14496-12:2015 \u{a7} 8.11.1.1",
                    ));
                }
                if b.payload_pos.checked_add(b.payload_len).is_none_or(|e| e > len) {
                    return Err(HdrError::Invalid("unread box content or bad parser sync"));
                }
                if b.payload_len > META_CAP {
                    return Ok(Fast::Fallback);
                }
                meta_payload = Some(sr.read_payload(b.payload_len)?);
            }
            b"mdat" => {
                if b.payload_len > 0 {
                    let end = b.payload_pos.checked_add(b.payload_len).ok_or(HdrError::Eof)?;
                    if end > len {
                        return Err(HdrError::Invalid("unread box content or bad parser sync"));
                    }
                    mdats.push(Mdat { offset: b.payload_pos, len: b.payload_len });
                    sr.skip_payload(b.payload_len)?;
                }
            }
            _ => sr.skip_payload(b.payload_len)?,
        }
    }
    let meta_payload = meta_payload.ok_or(HdrError::Invalid("missing meta"))?;
    let (meta, facts) = meta_facts(&meta_payload)?;
    let (start, total) = match locate_item(&meta, &mdats, meta.primary_item_id)? {
        ItemLoc::Fallback => return Ok(Fast::Fallback),
        ItemLoc::Found(start, len) => (start, len),
        ItemLoc::Missing => (0, 0),
    };
    if let Some(alpha_id) = alpha_item_id(&meta) {
        match locate_item(&meta, &mdats, alpha_id)? {
            ItemLoc::Fallback => return Ok(Fast::Fallback),
            ItemLoc::Found(_, _) | ItemLoc::Missing => {}
        }
    }
    let primary = if total > 0 {
        let cap = total.min(ITEM_PREFIX_CAP as u64) as usize;
        sr.r.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; cap];
        sr.read_exact(&mut buf)?;
        buf
    } else {
        Vec::new()
    };
    Ok(Fast::Found(ProbeData { facts, primary, primary_total: total }))
}

type SliceBox<'a> = ([u8; 4], &'a [u8], &'a [u8], usize);

fn next_slice_box(data: &[u8], base: usize) -> HResult<Option<SliceBox<'_>>> {
    let mut cur = data;
    let head = match read_box_header(&mut cur) {
        Ok(h) => h,
        Err(HdrError::Eof) => return Ok(None),
        Err(e) => return Err(e),
    };
    let header_len = data.len() - cur.len();
    let payload_start = base + header_len;
    let declared = usize::try_from(head.size - head.offset).map_err(|_| HdrError::Eof)?;
    if declared > cur.len() {
        return Err(HdrError::Invalid("unread box content or bad parser sync"));
    }
    let (payload, after) = cur.split_at(declared);
    Ok(Some((head.name, payload, after, payload_start)))
}

pub(crate) fn header_slice_fast(bytes: &[u8]) -> HResult<Fast<SliceData>> {
    let mut rest = bytes;
    let mut base = 0usize;
    let mut meta_payload: Option<&[u8]> = None;
    let mut mdats: Vec<Mdat> = Vec::new();
    let mut first = true;
    while let Some((kind, payload, after, payload_start)) = next_slice_box(rest, base)? {
        base = payload_start + payload.len();
        rest = after;
        if first {
            first = false;
            if kind != *b"ftyp" {
                return Err(HdrError::Invalid("'ftyp' box must occur first"));
            }
            validate_ftyp(payload)?;
            continue;
        }
        match &kind {
            b"meta" => {
                if meta_payload.is_some() {
                    return Err(HdrError::Invalid(
                        "There should be zero or one meta boxes per ISO 14496-12:2015 \u{a7} 8.11.1.1",
                    ));
                }
                meta_payload = Some(payload);
            }
            b"mdat" if !payload.is_empty() => {
                mdats.push(Mdat { offset: payload_start as u64, len: payload.len() as u64 });
            }
            _ => {}
        }
    }
    let meta_payload = meta_payload.ok_or(HdrError::Invalid("missing meta"))?;
    let (meta, facts) = meta_facts(meta_payload)?;
    let (start, total) = match locate_item(&meta, &mdats, meta.primary_item_id)? {
        ItemLoc::Fallback => return Ok(Fast::Fallback),
        ItemLoc::Found(start, len) => (start as usize, len as usize),
        ItemLoc::Missing => (0, 0),
    };
    if let Some(alpha_id) = alpha_item_id(&meta) {
        match locate_item(&meta, &mdats, alpha_id)? {
            ItemLoc::Fallback => return Ok(Fast::Fallback),
            ItemLoc::Found(_, _) | ItemLoc::Missing => {}
        }
    }
    let _ = total;
    Ok(Fast::Found(SliceData { facts, primary: (start, total) }))
}

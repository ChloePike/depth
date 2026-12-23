//! Frames (design 5.3, A7): a 48-byte little-endian header, then one zstd frame of varint-length-delimited `Record`s.
//! The same bytes sit in the hot ring, in segment files, on the wire and in R2.
//!
//! | off | size | field      |                                              |
//! | 0   | 2    | magic      | 0x4644 "DF"                                  |
//! | 2   | 1    | ver        | 1                                            |
//! | 3   | 1    | flags      | bit0 HIST, bit1 CONTROL                      |
//! | 4   | 2    | topic      | venue 4 bits, market 2, class 2, bucket 8    |
//! | 6   | 2    | dict_id    | zstd dictionary, 0 = none                    |
//! | 8   | 4    | epoch      | process epoch (0 for HIST)                   |
//! | 12  | 4    | seq        | per (topic, epoch) from 0; HIST: file order  |
//! | 16  | 4    | n          | records                                      |
//! | 20  | 4    | raw_len    | uncompressed body                            |
//! | 24  | 4    | zlen       | compressed body                              |
//! | 28  | 4    | crc        | CRC-32C of bytes 0..28, 32..48 and the body  |
//! | 32  | 8    | first_recv | min Record.recv                              |
//! | 40  | 8    | last_recv  | max Record.recv                              |
use std::collections::HashMap;
use std::io;

pub const MAGIC: u16 = 0x4644;
pub const VER: u8 = 1;
pub const HEADER: usize = 48;
/// Artifact frame: epoch 0, seq = position in the artifact file.
pub const HIST: u8 = 1;
/// Control frame (Hello, ReplayDone, Gap, SeriesHead): topic CONTROL_TOPIC, epoch 0, compressed, never stored.
pub const CONTROL: u8 = 2;
pub const CONTROL_TOPIC: u16 = 0xFFFF;
/// Largest body (compressed or raw) a reader accepts.
pub const MAX_BODY: u32 = 64 << 20;

pub fn topic(venue: u8, market: u8, class: u8, bucket: u8) -> u16 {
    u16::from(venue & 15) << 12 | u16::from(market & 3) << 10 | u16::from(class & 3) << 8 | u16::from(bucket)
}
/// (venue, market, class, bucket)
pub fn topic_parts(t: u16) -> (u8, u8, u8, u8) { ((t >> 12) as u8, (t >> 10 & 3) as u8, (t >> 8 & 3) as u8, t as u8) }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub flags: u8, pub topic: u16, pub dict_id: u16, pub epoch: u32, pub seq: u32,
    pub n: u32, pub raw_len: u32, pub zlen: u32, pub crc: u32, pub first_recv: i64, pub last_recv: i64,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER] {
        let mut b = [0; HEADER];
        b[0..2].copy_from_slice(&MAGIC.to_le_bytes());
        (b[2], b[3]) = (VER, self.flags);
        b[4..6].copy_from_slice(&self.topic.to_le_bytes());
        b[6..8].copy_from_slice(&self.dict_id.to_le_bytes());
        for (i, v) in [self.epoch, self.seq, self.n, self.raw_len, self.zlen, self.crc].into_iter().enumerate() {
            b[8 + 4 * i..12 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
        b[32..40].copy_from_slice(&self.first_recv.to_le_bytes());
        b[40..48].copy_from_slice(&self.last_recv.to_le_bytes());
        b
    }

    /// Magic and version only; `check` also verifies the CRC.
    pub fn decode(b: &[u8]) -> Option<Header> {
        let b = b.get(..HEADER)?;
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let i64_at = |i: usize| i64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        (u16_at(0) == MAGIC && b[2] == VER).then(|| Header {
            flags: b[3], topic: u16_at(4), dict_id: u16_at(6), epoch: u32_at(8), seq: u32_at(12), n: u32_at(16),
            raw_len: u32_at(20), zlen: u32_at(24), crc: u32_at(28), first_recv: i64_at(32), last_recv: i64_at(40),
        })
    }

    /// Frames of one topic order lexicographically by (epoch, seq).
    pub fn pos(&self) -> (u32, u32) { (self.epoch, self.seq) }
    pub fn hist(&self) -> bool { self.flags & HIST != 0 }
}

/// CRC-32C over a whole frame minus its crc field.
fn crc(frame: &[u8]) -> u32 { crc32c::crc32c_append(crc32c::crc32c(&frame[..28]), &frame[32..]) }

/// A sealed frame: header and body in one buffer, written to disk and sockets as is.
#[derive(Debug)]
pub struct Frame { pub head: Header, pub bytes: Vec<u8> }
impl Frame { pub fn body(&self) -> &[u8] { &self.bytes[HEADER..] } }

/// The header of an intact frame at the start of `b` (more bytes may follow), CRC verified.
pub fn check(b: &[u8]) -> Option<Header> {
    let h = Header::decode(b)?;
    let end = HEADER + h.zlen as usize;
    (h.zlen <= MAX_BODY && b.len() >= end && crc(&b[..end]) == h.crc).then_some(h)
}

/// Every intact frame of `buf` in order as (header, whole frame bytes). A bad magic, version or CRC moves on to the next
/// magic; a truncated tail ends the scan. Returns the bytes skipped (damage, or the unfinished tail of a file still
/// being written or cut by a crash).
pub fn scan<'a>(buf: &'a [u8], mut f: impl FnMut(&Header, &'a [u8])) -> usize {
    let (mut i, mut skipped) = (0, 0);
    while i + HEADER <= buf.len() {
        if let Some(h) = check(&buf[i..]) {
            let end = i + HEADER + h.zlen as usize;
            f(&h, &buf[i..end]);
            i = end;
            continue;
        }
        let m = MAGIC.to_le_bytes();
        let next = buf[i + 1..].windows(3).position(|w| w == [m[0], m[1], VER]).map_or(buf.len(), |p| i + 1 + p);
        skipped += next - i;
        i = next;
    }
    skipped + buf.len() - i
}

/// The Record bodies of a decompressed frame, in order; stops at a malformed length.
pub fn records(mut raw: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let mut b = raw;
        let n = prost::decode_length_delimiter(&mut b).ok()?;
        let (r, rest) = b.split_at_checked(n)?;
        raw = rest;
        Some(r)
    })
}

/// zstd level 1 with one reused context (one per shard task), optionally with a dictionary.
/// `buf` is the compress-bound scratch, reused: a frame keeps only its compressed bytes (a truncated bound-sized Vec kept
/// the raw size's capacity, 5-10x what the server's 1 MB rings counted, 2026-11-03).
pub struct Framer { z: zstd::bulk::Compressor<'static>, dict_id: u16, buf: Vec<u8> }

impl Framer {
    /// `dict`: (id, bytes); ids are never reused, so a dictionary mismatch is a decoder error, not garbage.
    pub fn new(dict: Option<(u16, &[u8])>) -> io::Result<Self> {
        Ok(match dict {
            Some((id, d)) => Framer { z: zstd::bulk::Compressor::with_dictionary(1, d)?, dict_id: id, buf: vec![] },
            None => Framer { z: zstd::bulk::Compressor::new(1)?, dict_id: 0, buf: vec![] },
        })
    }

    /// Frames `raw` (h.n length-delimited Records). `h` brings flags, topic, epoch, seq, n and the recv range;
    /// dict_id, lengths and crc are filled in here.
    pub fn seal(&mut self, mut h: Header, raw: &[u8]) -> io::Result<Frame> {
        debug_assert!(!h.hist() || h.epoch == 0, "HIST frames carry epoch 0");
        let need = HEADER + zstd::zstd_safe::compress_bound(raw.len());
        if self.buf.len() < need { self.buf.resize(need, 0) }
        let zlen = if raw.len() < RAW_BELOW { stored(raw, &mut self.buf[HEADER..]) } else { self.z.compress_to_buffer(raw, &mut self.buf[HEADER..need])? };
        let mut b = self.buf[..HEADER + zlen].to_vec();
        (h.dict_id, h.raw_len, h.zlen, h.crc) = (self.dict_id, raw.len() as u32, zlen as u32, 0);
        b[..HEADER].copy_from_slice(&h.encode());
        h.crc = crc(&b);
        b[28..32].copy_from_slice(&h.crc.to_le_bytes());
        Ok(Frame { head: h, bytes: b })
    }
}

/// Bodies shorter than this go out as a zstd frame of one raw block, built here: zstd-1 made frames under 64 bytes 16%
/// larger and saved 5% under 128 (2026-10 segments), but built its Huffman table for every one of 64 bytes or more.
/// Any zstd decoder reads it, with or without a dictionary (no dictionary id in the frame).
const RAW_BELOW: usize = 512;

/// `raw` as a single-segment zstd frame of one raw block into `out`; its length. 9 or 10 bytes over `raw` (what zstd
/// itself writes for an input it cannot shrink): magic, descriptor (single segment; content size in 1 byte, or in 2
/// bytes as size - 256 from 256 on), content size, block header (last, raw, size).
fn stored(raw: &[u8], out: &mut [u8]) -> usize {
    debug_assert!(raw.len() < 256 + 65_536);
    let n = raw.len();
    let fcs: &[u8] = if n < 256 { &[0x20, n as u8] } else { &[0x60, (n - 256) as u8, ((n - 256) >> 8) as u8] };
    out[..4].copy_from_slice(&[0x28, 0xB5, 0x2F, 0xFD]);
    out[4..4 + fcs.len()].copy_from_slice(fcs);
    let at = 4 + fcs.len();
    let block = (n as u32) << 3 | 1;
    out[at..at + 3].copy_from_slice(&[block as u8, (block >> 8) as u8, (block >> 16) as u8]);
    out[at + 3..at + 3 + n].copy_from_slice(raw);
    at + 3 + n
}

/// One decompression context per dictionary id (0 = none).
pub struct Unframer { z: HashMap<u16, zstd::bulk::Decompressor<'static>> }

impl Unframer {
    pub fn new() -> io::Result<Self> { Ok(Unframer { z: HashMap::from([(0, zstd::bulk::Decompressor::new()?)]) }) }

    pub fn add_dict(&mut self, id: u16, dict: &[u8]) -> io::Result<()> {
        self.z.insert(id, zstd::bulk::Decompressor::with_dictionary(dict)?);
        Ok(())
    }

    /// The raw body of a checked frame (`body` = the bytes after the header).
    pub fn body(&mut self, h: &Header, body: &[u8]) -> io::Result<Vec<u8>> {
        if h.raw_len > MAX_BODY { return Err(io::Error::other(format!("raw_len {} too large", h.raw_len))) }
        let z = self.z.get_mut(&h.dict_id).ok_or_else(|| io::Error::other(format!("unknown dictionary {}", h.dict_id)))?;
        let raw = z.decompress(body, h.raw_len as usize)?;
        if raw.len() != h.raw_len as usize { return Err(io::Error::other("raw_len mismatch")) }
        Ok(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ev, Record, Trade};
    use prost::Message;

    fn raw(recvs: &[i64]) -> Vec<u8> {
        let mut b = vec![];
        for &recv in recvs {
            Record { recv, ts: recv, sym: 7, ev: Some(Ev::Trade(Trade { px: 100.5, qty: 1.0, buy: true, ..Default::default() })), ..Default::default() }
                .encode_length_delimited(&mut b).unwrap();
        }
        b
    }

    fn frame(z: &mut Framer, epoch: u32, seq: u32, recvs: &[i64]) -> Frame {
        let h = Header { topic: topic(1, 2, 0, 3), epoch, seq, n: recvs.len() as u32, first_recv: recvs[0], last_recv: *recvs.last().unwrap(), ..Default::default() };
        z.seal(h, &raw(recvs)).unwrap()
    }

    /// a frame holds its compressed bytes only: rings count `bytes.len()`, the memory is the capacity
    #[test]
    fn a_frame_keeps_only_its_compressed_bytes() {
        let mut z = Framer::new(None).unwrap();
        let big = frame(&mut z, 1, 1, &vec![10; 5_000]);
        assert!(big.bytes.len() < 5_000 * 10 / 4, "compresses");
        assert_eq!(big.bytes.capacity(), big.bytes.len());
        let small = frame(&mut z, 1, 2, &[10]);
        assert_eq!((small.bytes.capacity(), check(&small.bytes)), (small.bytes.len(), Some(small.head)));
    }

    #[test]
    fn round_trip() {
        let mut z = Framer::new(None).unwrap();
        let f = frame(&mut z, 5, 9, &[10, 11, 12]);
        assert_eq!(&f.bytes[..4], &[0x44, 0x46, 1, 0]);
        assert_eq!(u32::from_le_bytes(f.bytes[28..32].try_into().unwrap()), f.head.crc);
        assert_eq!(i64::from_le_bytes(f.bytes[32..40].try_into().unwrap()), 10);
        assert_eq!(check(&f.bytes), Some(f.head));
        assert_eq!(Header::decode(&f.head.encode()), Some(f.head));
        let h = f.head;
        assert_eq!((h.epoch, h.seq, h.n, h.raw_len as usize, h.zlen as usize), (5, 9, 3, raw(&[10, 11, 12]).len(), f.bytes.len() - HEADER));
        assert_eq!(topic_parts(h.topic), (1, 2, 0, 3));
        let body = Unframer::new().unwrap().body(&h, f.body()).unwrap();
        let got: Vec<i64> = records(&body).map(|r| Record::decode(r).unwrap().recv).collect();
        assert_eq!(got, [10, 11, 12]);
    }

    #[test]
    fn crc_failure_and_resync() {
        let mut z = Framer::new(None).unwrap();
        let fs: Vec<Frame> = (0..3).map(|i| frame(&mut z, 1, i, &[i as i64, i as i64 + 1])).collect();
        let seqs = |buf: &[u8]| { let mut v = vec![]; let skipped = scan(buf, |h, _| v.push(h.seq)); (v, skipped) };
        let mut buf: Vec<u8> = fs.iter().flat_map(|f| f.bytes.clone()).collect();
        assert_eq!(seqs(&buf), (vec![0, 1, 2], 0));
        // a flipped body byte of frame 1, then a flipped first_recv byte (CRC covers 32..48 too)
        let at = fs[0].bytes.len() + HEADER + 2;
        buf[at] ^= 0xFF;
        assert_eq!(seqs(&buf), (vec![0, 2], fs[1].bytes.len()));
        buf[at] ^= 0xFF;
        buf[fs[0].bytes.len() + 33] ^= 1;
        assert_eq!(seqs(&buf).0, [0, 2]);
        buf[fs[0].bytes.len() + 33] ^= 1;
        // garbage between frames (a torn write the writer appended after) is skipped
        buf.splice(fs[0].bytes.len()..fs[0].bytes.len(), [0x44, 0x46, 1, 9, 9, 9, 7]);
        assert_eq!(seqs(&buf), (vec![0, 1, 2], 7));
    }

    #[test]
    fn truncated() {
        let mut z = Framer::new(None).unwrap();
        let fs: Vec<Frame> = (0..3).map(|i| frame(&mut z, 1, i, &[i as i64])).collect();
        let buf: Vec<u8> = fs.iter().flat_map(|f| f.bytes.clone()).collect();
        let two = fs[0].bytes.len() + fs[1].bytes.len();
        for cut in [buf.len() - 1, buf.len() - 30, two + 5, two] {
            let mut v = vec![];
            let skipped = scan(&buf[..cut], |h, _| v.push(h.seq));
            assert_eq!(v, [0, 1]);
            assert_eq!(skipped, cut - two);
        }
    }

    #[test]
    fn hist_flag_and_epoch_order() {
        let mut z = Framer::new(None).unwrap();
        let h = Header { flags: HIST, topic: topic(0, 2, 2, 1), seq: 3, n: 1, first_recv: 1, last_recv: 1, ..Default::default() };
        let f = z.seal(h, &raw(&[1])).unwrap();
        let back = check(&f.bytes).unwrap();
        assert!(back.hist() && back.flags & CONTROL == 0 && back.epoch == 0);
        // (epoch, seq) is lexicographic: a restart's seq 0 comes after the old epoch's last frame
        let a = Header { epoch: 9, seq: 1_000_000, ..Default::default() };
        let b = Header { epoch: 10, seq: 0, ..Default::default() };
        assert!(a.pos() < b.pos());
    }

    #[test]
    fn dictionary() {
        let dict = raw(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut z = Framer::new(Some((42, &dict))).unwrap();
        // past RAW_BELOW, so the dictionary compresses it
        let f = frame(&mut z, 1, 0, &[3, 4, 5, 6, 7, 8]);
        assert_eq!(f.head.dict_id, 42);
        let mut u = Unframer::new().unwrap();
        assert!(u.body(&f.head, f.body()).is_err());
        u.add_dict(42, &dict).unwrap();
        assert_eq!(u.body(&f.head, f.body()).unwrap(), raw(&[3, 4, 5, 6, 7, 8]));
    }

    /// Bodies under RAW_BELOW are one raw zstd block, the rest zstd-1; both decode to the same bytes in any decoder
    /// (an old client's Unframer, one holding a dictionary, plain zstd), and a raw frame is what zstd writes for input
    /// it cannot shrink.
    #[test]
    fn small_bodies_are_raw_zstd_frames() {
        let mut z = Framer::new(None).unwrap();
        let mut d = zstd::bulk::Decompressor::with_dictionary(&raw(&[1, 2, 3, 4, 5, 6, 7, 8])).unwrap();
        let (mut small, mut big) = (0, 0);
        for n in (1..12).chain([30, 60, 100]) {
            let recvs: Vec<i64> = (0..n).collect();
            let f = frame(&mut z, 1, n as u32, &recvs);
            let body = raw(&recvs);
            assert_eq!(check(&f.bytes), Some(f.head));
            assert_eq!(Unframer::new().unwrap().body(&f.head, f.body()).unwrap(), body);
            assert_eq!(d.decompress(f.body(), body.len()).unwrap(), body);
            assert_eq!(zstd::stream::decode_all(f.body()).unwrap(), body);
            if body.len() < RAW_BELOW { small += 1; assert_eq!(f.head.zlen as usize, body.len() + if body.len() < 256 { 9 } else { 10 }) } else { big += 1; assert!((f.head.zlen as usize) < body.len()) }
        }
        assert!(small > 1 && big > 1, "{small} raw, {big} compressed");
        // what zstd itself writes for input it cannot shrink, 1- and 2-byte content sizes
        for len in [60u32, 255, 256, 300, 511] {
            let noise: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
            let mut out = vec![0; 600];
            let n = stored(&noise, &mut out);
            let z = zstd::bulk::compress(&noise, 1).unwrap();
            // under 256 zstd stores this input raw too; from 256 on it squeezes a few bytes, so only its header compares
            if len < 256 { assert_eq!(&out[..n], &z[..], "{len}") } else { assert_eq!(&out[..7], &z[..7], "{len}") }
            assert_eq!(zstd::stream::decode_all(&out[..n]).unwrap(), noise, "{len}");
        }
    }
}

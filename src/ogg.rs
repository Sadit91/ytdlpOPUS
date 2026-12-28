//! Pure-Rust Ogg/Opus container editing.
//!
//! Parses Ogg pages, reads/writes Vorbis comments, and embeds album art as a
//! base64 `METADATA_BLOCK_PICTURE` Vorbis comment — the exact layout that
//! opusenc/libopusenc and mutagen write (type 3 = front cover, which is what
//! players actually read; raw or lowercase tags are ignored).
//!
//! Audio packet payloads are copied byte-for-byte. Only page headers
//! (sequence numbers + CRC) of rebuilt pages are rewritten, and audio pages
//! keep their original granule positions, so the stream is never altered.

use base64::{engine::general_purpose::STANDARD, Engine as _};

const OGG_MAGIC: &[u8; 4] = b"OggS";
const CRC_POLY: u32 = 0x04C11DB7;

fn crc_table() -> &'static [u32; 256] {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for i in 0u32..256 {
            let mut c = i << 24;
            for _ in 0..8 {
                c = if c & 0x8000_0000 != 0 {
                    (c << 1) ^ CRC_POLY
                } else {
                    c << 1
                };
            }
            table[i as usize] = c;
        }
        table
    })
}

/// Ogg CRC-32 (poly 0x04C11DB7, MSB-first, init 0, no reflection, no xorout).
pub fn ogg_crc(data: &[u8]) -> u32 {
    let table = crc_table();
    let mut crc = 0u32;
    for &b in data {
        crc = (crc << 8) ^ table[((crc >> 24) as usize) ^ (b as usize)];
    }
    crc
}

pub struct Page {
    pub offset: usize,
    pub size: usize,
    pub serial: u32,
    pub seq: u32,
    pub flags: u8,
    pub lacing_start: usize,
    pub lacing_len: usize,
}

impl Page {
    pub fn payload<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        let s = self.lacing_start + self.lacing_len;
        let end = s + self.size - 27 - self.lacing_len;
        &data[s..end]
    }

    pub fn raw<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.offset..self.offset + self.size]
    }
}

pub fn parse(data: &[u8]) -> Result<Vec<Page>, String> {
    let n = data.len();
    if n < 27 {
        return Err("file too small to be an Ogg file".to_string());
    }
    let mut pos = 0usize;
    // Resync to the first page if the file doesn't start with one.
    if &data[..4] != OGG_MAGIC {
        let next = data[4..]
            .windows(4)
            .position(|w| w == OGG_MAGIC)
            .ok_or_else(|| "no Ogg pages found".to_string())?;
        pos = next + 4;
    }
    let mut pages = Vec::new();
    while pos + 27 <= n {
        if &data[pos..pos + 4] != OGG_MAGIC {
            match data[pos..].windows(4).position(|w| w == OGG_MAGIC) {
                Some(o) => {
                    pos += o;
                    continue;
                }
                None => break,
            }
        }
        let serial = u32::from_le_bytes(data[pos + 14..pos + 18].try_into().unwrap());
        let seq = u32::from_le_bytes(data[pos + 18..pos + 22].try_into().unwrap());
        let flags = data[pos + 5];
        let nseg = data[pos + 26] as usize;
        if pos + 27 + nseg > n {
            break;
        }
        let lacing = &data[pos + 27..pos + 27 + nseg];
        let payload_len: usize = lacing.iter().map(|&s| s as usize).sum();
        if pos + 27 + nseg + payload_len > n {
            break; // truncated page
        }
        let size = 27 + nseg + payload_len;
        pages.push(Page {
            offset: pos,
            size,
            serial,
            seq,
            flags,
            lacing_start: pos + 27,
            lacing_len: nseg,
        });
        pos += size;
    }
    if pages.is_empty() {
        return Err("no valid Ogg pages found".to_string());
    }
    Ok(pages)
}

/// Split a page payload into complete packets using its lacing table.
/// A trailing partial packet (page ends mid-packet, last lacing == 255) is
/// not included; callers check `lacing.last() == Some(&255)` for that.
fn split_packets<'a>(payload: &'a [u8], lacing: &[u8]) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut cursor = 0usize;
    for &s in lacing {
        cursor += s as usize;
        if s != 255 {
            out.push(&payload[start..cursor]);
            start = cursor;
        }
    }
    out
}

fn read_u32_le(data: &[u8], off: usize) -> Result<u32, String> {
    if off + 4 > data.len() {
        return Err("truncated comment header".to_string());
    }
    Ok(u32::from_le_bytes(data[off..off + 4].try_into().unwrap()))
}

/// Parse an OpusTags packet into vendor string + comment list.
fn parse_tags(pkt: &[u8]) -> Result<(Vec<u8>, Vec<(String, String)>), String> {
    if pkt.len() < 8 || &pkt[..8] != b"OpusTags" {
        return Err("not an OpusTags packet".to_string());
    }
    let mut off = 8usize;
    let vlen = read_u32_le(pkt, off)? as usize;
    off += 4;
    if off + vlen > pkt.len() {
        return Err("truncated vendor string".to_string());
    }
    let vendor = pkt[off..off + vlen].to_vec();
    off += vlen;
    let count = read_u32_le(pkt, off)? as usize;
    off += 4;
    let mut comments = Vec::new();
    for _ in 0..count {
        let len = read_u32_le(pkt, off)? as usize;
        off += 4;
        if off + len > pkt.len() {
            break;
        }
        let s = &pkt[off..off + len];
        off += len;
        if let Some(eq) = s.iter().position(|&b| b == b'=') {
            let tag = String::from_utf8_lossy(&s[..eq]).to_string();
            let val = String::from_utf8_lossy(&s[eq + 1..]).to_string();
            comments.push((tag, val));
        }
    }
    Ok((vendor, comments))
}

/// Build a FLAC-style picture block (the layout mutagen / opusenc use):
/// type, mime (+len), description (+len), width, height, depth, colors, data (+len).
fn picture_block(
    kind: u32,
    mime: &str,
    width: u32,
    height: u32,
    depth: u32,
    colors: u32,
    data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + mime.len() + data.len());
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&(mime.len() as u32).to_be_bytes());
    out.extend_from_slice(mime.as_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // empty description
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&depth.to_be_bytes());
    out.extend_from_slice(&colors.to_be_bytes());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// Serialize one Ogg page (header + lacing + payload) with a correct CRC.
fn serialize_page(
    flags: u8,
    granule: i64,
    serial: u32,
    seq: u32,
    lacing: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let mut page = Vec::with_capacity(27 + lacing.len() + payload.len());
    page.extend_from_slice(OGG_MAGIC);
    page.push(0); // version
    page.push(flags);
    page.extend_from_slice(&granule.to_le_bytes());
    page.extend_from_slice(&serial.to_le_bytes());
    page.extend_from_slice(&seq.to_le_bytes());
    page.extend_from_slice(&[0, 0, 0, 0]); // CRC placeholder
    page.push(lacing.len() as u8);
    page.extend_from_slice(lacing);
    page.extend_from_slice(payload);
    let crc = ogg_crc(&page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
    page
}

/// Split a comment packet into Ogg pages (4080-byte chunks, like mutagen's
/// from_packets) and serialize them. Continuation pages carry granule -1;
/// the page where the packet terminates carries granule 0 (this is what
/// mutagen and ffmpeg's ogg muxer both write — a terminating metadata page
/// with granule -1 makes strict demuxers such as ffmpeg log
/// "Page at N is missing granule").
fn comment_pages(packet: &[u8], serial: u32, first_seq: u32) -> Vec<Vec<u8>> {
    const CHUNK: usize = (4096 / 255) * 255; // 4080
    let mut out = Vec::new();
    let mut off = 0usize;
    let mut seq = first_seq;
    let mut idx = 0;
    while off < packet.len() {
        let end = (off + CHUNK).min(packet.len());
        let payload = &packet[off..end];
        let last = end >= packet.len();
        let mut lacing = Vec::with_capacity(payload.len() / 255 + 1);
        let n255 = payload.len() / 255;
        let rem = payload.len() % 255;
        for _ in 0..n255 {
            lacing.push(255);
        }
        // Intermediate pages always have rem == 0 (exact CHUNK); if the packet
        // continues, the all-255 lacing signals that. The final page appends
        // `rem` (or a 0 terminator when rem == 0) to close the packet.
        if last || rem != 0 {
            lacing.push(rem as u8);
        }
        let flags = if idx == 0 { 0 } else { 1 }; // continuation bit
        let granule = if last { 0 } else { -1 };
        out.push(serialize_page(flags, granule, serial, seq, &lacing, payload));
        seq += 1;
        idx += 1;
        off = end;
    }
    out
}

/// Patch a raw page's sequence number and recompute its CRC.
/// (Payload, flags, granule and serial stay untouched.)
fn patch_page(raw: &[u8], new_seq: u32) -> Vec<u8> {
    let mut out = raw.to_vec();
    out[18..22].copy_from_slice(&new_seq.to_le_bytes());
    // The CRC is computed over the page with the CRC field zeroed.
    out[22..26].copy_from_slice(&[0, 0, 0, 0]);
    let crc = ogg_crc(&out);
    out[22..26].copy_from_slice(&crc.to_le_bytes());
    out
}

/// Embed title/artist/album and (optionally) album art into an Ogg Opus file.
///
/// `picture` is `(jpeg_bytes, mime, width, height)`. Returns the new file
/// bytes. Audio data is preserved byte-for-byte.
pub fn embed(
    data: &[u8],
    title: Option<&str>,
    artist: Option<&str>,
    album: Option<&str>,
    picture: Option<(&[u8], &str, u32, u32)>,
) -> Result<Vec<u8>, String> {
    let pages = parse(data)?;

    // ---- locate the OpusHead (ID) page ----
    let id_idx = pages
        .iter()
        .position(|p| p.payload(data).starts_with(b"OpusHead"))
        .ok_or_else(|| "not an Ogg Opus file (no OpusHead)".to_string())?;
    let serial = pages[id_idx].serial;

    // ---- locate the OpusTags (comment) pages, if any ----
    let mut comment_idx: Option<usize> = None;
    let mut last_comment_idx: Option<usize> = None;
    let mut vendor: Vec<u8> = Vec::new();
    let mut existing: Vec<(String, String)> = Vec::new();
    let mut first_comment_seq: u32 = 0;

    if let Some(start) = pages
        .iter()
        .enumerate()
        .find(|(_, p)| {
            p.serial == serial && p.payload(data).starts_with(b"OpusTags") && p.flags & 1 == 0
        })
        .map(|(i, _)| i)
    {
        let idx = start;
        let mut packet: Vec<u8> = Vec::new();
        // First comment page: the packet starts here.
        {
            let p = &pages[idx];
            let payload = p.payload(data);
            let lacing = &data[p.lacing_start..p.lacing_start + p.lacing_len];
            if lacing.last() == Some(&255) {
                // Packet continues onto following pages.
                packet.extend_from_slice(payload);
            } else {
                let pkts = split_packets(payload, lacing);
                if pkts.is_empty() {
                    return Err("malformed OpusTags page".to_string());
                }
                packet.extend_from_slice(pkts[0]);
                // The comment packet must occupy the whole page (no audio
                // packed onto it). ffmpeg/mutagen always do this.
                let total: usize = lacing.iter().map(|&s| s as usize).sum();
                if pkts[0].len() != total {
                    return Err("unexpected extra packets on OpusTags page".to_string());
                }
            }
            first_comment_seq = p.seq;
        }
        // Continuation pages.
        let mut j = idx + 1;
        while j < pages.len() {
            let p = &pages[j];
            if p.serial != serial || p.flags & 1 == 0 {
                break;
            }
            packet.extend_from_slice(p.payload(data));
            let lacing = &data[p.lacing_start..p.lacing_start + p.lacing_len];
            if lacing.last() != Some(&255) {
                // Packet ends on this page; make sure nothing else is on it.
                let mut end_of_first = 0usize;
                for &s in lacing {
                    end_of_first += s as usize;
                    if s != 255 {
                        break;
                    }
                }
                let total: usize = lacing.iter().map(|&s| s as usize).sum();
                if end_of_first != total {
                    return Err("mixed comment/audio page not supported".to_string());
                }
                last_comment_idx = Some(j);
                break;
            }
            last_comment_idx = Some(j);
            j += 1;
        }
        comment_idx = Some(start);
        let (v, c) = parse_tags(&packet)?;
        vendor = v;
        existing = c;
    }

    // ---- assemble the new comment list ----
    let mut tags: Vec<(String, String)> = Vec::new();
    if let Some(t) = title {
        if !t.is_empty() && t != "Unknown Title" {
            tags.push(("TITLE".to_string(), t.to_string()));
        }
    }
    if let Some(a) = artist {
        if !a.is_empty() && a != "Unknown Artist" {
            tags.push(("ARTIST".to_string(), a.to_string()));
        }
    }
    if let Some(al) = album {
        if !al.is_empty() && al != "Unknown Album" {
            tags.push(("ALBUM".to_string(), al.to_string()));
        }
    }
    // Keep any other existing comments (skip the ones we set above).
    for (k, v) in existing {
        let ku = k.to_uppercase();
        if ku == "TITLE" || ku == "ARTIST" || ku == "ALBUM" || ku == "METADATA_BLOCK_PICTURE" {
            continue;
        }
        tags.push((ku, v));
    }
    if let Some((pdata, mime, w, h)) = picture {
        let block = picture_block(3, mime, w, h, 24, 0, pdata); // type 3 = front cover
        tags.push(("METADATA_BLOCK_PICTURE".to_string(), STANDARD.encode(&block)));
    }

    let mut pkt: Vec<u8> = Vec::new();
    pkt.extend_from_slice(b"OpusTags");
    let vendor = if vendor.is_empty() {
        b"ytdlpopus 1.0".to_vec()
    } else {
        vendor
    };
    pkt.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    pkt.extend_from_slice(&vendor);
    pkt.extend_from_slice(&(tags.len() as u32).to_le_bytes());
    for (k, v) in &tags {
        let mut kv = String::with_capacity(k.len() + 1 + v.len());
        kv.push_str(k);
        kv.push('=');
        kv.push_str(v);
        pkt.extend_from_slice(&(kv.len() as u32).to_le_bytes());
        pkt.extend_from_slice(kv.as_bytes());
    }

    // ---- rebuild the file ----
    let cseq = match comment_idx {
        Some(_) => first_comment_seq,
        None => pages[id_idx].seq + 1, // insert comments right after the ID page
    };
    let new_comment_pages = comment_pages(&pkt, serial, cseq);
    let next_seq = cseq + new_comment_pages.len() as u32;

    let mut out: Vec<u8> = Vec::with_capacity(data.len() + 4096);
    // ID page, byte-identical.
    out.extend_from_slice(pages[id_idx].raw(data));
    // Fresh comment pages.
    for pg in &new_comment_pages {
        out.extend_from_slice(pg);
    }
    // Every other page: raw copy, renumbered (keeps granules/payload intact).
    let mut seq = next_seq;
    for (i, p) in pages.iter().enumerate() {
        if i == id_idx {
            continue;
        }
        let is_comment_page = match comment_idx {
            Some(ci) => {
                let end = last_comment_idx.unwrap_or(ci);
                (ci..=end).contains(&i)
            }
            None => false,
        };
        if is_comment_page {
            continue;
        }
        if p.serial == serial {
            out.extend_from_slice(&patch_page(p.raw(data), seq));
            seq += 1;
        } else {
            // A different logical stream: leave it completely untouched.
            out.extend_from_slice(p.raw(data));
        }
    }
    Ok(out)
}
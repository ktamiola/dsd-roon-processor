//! Minimal DSF container writer/reader (stereo, 1-bit).
//!
//! DSF stores per-channel blocks of 4096 bytes, LSB-first within each byte
//! (our pipeline is MSB-first, so bytes are bit-reversed on the way through).

use std::io::{Read, Write};

const BLOCK: usize = 4096;

pub fn write_dsf(
    path: &std::path::Path,
    fs: u32,
    l: &[u8],
    r: &[u8],
) -> anyhow::Result<()> {
    anyhow::ensure!(l.len() == r.len());
    let n_bytes = l.len();
    let blocks = n_bytes.div_ceil(BLOCK);
    let data_payload = blocks * BLOCK * 2;
    let sample_count = (n_bytes as u64) * 8;

    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let total_size = 28 + 52 + 12 + data_payload as u64;

    // DSD chunk
    f.write_all(b"DSD ")?;
    f.write_all(&28u64.to_le_bytes())?;
    f.write_all(&total_size.to_le_bytes())?;
    f.write_all(&0u64.to_le_bytes())?; // no metadata

    // fmt chunk
    f.write_all(b"fmt ")?;
    f.write_all(&52u64.to_le_bytes())?;
    f.write_all(&1u32.to_le_bytes())?; // version
    f.write_all(&0u32.to_le_bytes())?; // format id = DSD raw
    f.write_all(&2u32.to_le_bytes())?; // channel type = stereo
    f.write_all(&2u32.to_le_bytes())?; // channel num
    f.write_all(&fs.to_le_bytes())?;
    f.write_all(&1u32.to_le_bytes())?; // bits per sample (LSB first)
    f.write_all(&sample_count.to_le_bytes())?;
    f.write_all(&(BLOCK as u32).to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?; // reserved

    // data chunk
    f.write_all(b"data")?;
    f.write_all(&(12 + data_payload as u64).to_le_bytes())?;
    let mut lblock = [0x96u8; BLOCK]; // 0x69 bit-reversed = 0x96; pad = silence
    let mut rblock = [0x96u8; BLOCK];
    for b in 0..blocks {
        let start = b * BLOCK;
        let end = ((b + 1) * BLOCK).min(n_bytes);
        lblock.fill(0x96);
        rblock.fill(0x96);
        for (i, idx) in (start..end).enumerate() {
            lblock[i] = l[idx].reverse_bits();
            rblock[i] = r[idx].reverse_bits();
        }
        f.write_all(&lblock)?;
        f.write_all(&rblock)?;
    }
    f.flush()?;
    Ok(())
}

/// Read a stereo DSF file; returns (fs, l_bytes, r_bytes) MSB-first.
pub fn read_dsf(path: &std::path::Path) -> anyhow::Result<(u32, Vec<u8>, Vec<u8>)> {
    let mut f = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut hdr = [0u8; 28];
    f.read_exact(&mut hdr)?;
    anyhow::ensure!(&hdr[0..4] == b"DSD ", "not a DSF file");

    let mut fmt = [0u8; 64];
    f.read_exact(&mut fmt[..12])?;
    anyhow::ensure!(&fmt[0..4] == b"fmt ", "missing fmt chunk");
    let fmt_size = u64::from_le_bytes(fmt[4..12].try_into().unwrap()) as usize;
    let mut body = vec![0u8; fmt_size - 12];
    f.read_exact(&mut body)?;
    let channels = u32::from_le_bytes(body[12..16].try_into().unwrap());
    anyhow::ensure!(channels == 2, "only stereo supported");
    let fs = u32::from_le_bytes(body[16..20].try_into().unwrap());
    let bits = u32::from_le_bytes(body[20..24].try_into().unwrap());
    let sample_count = u64::from_le_bytes(body[24..32].try_into().unwrap());
    let block = u32::from_le_bytes(body[32..36].try_into().unwrap()) as usize;
    anyhow::ensure!(block == BLOCK, "unexpected block size {block}");

    let mut dhdr = [0u8; 12];
    f.read_exact(&mut dhdr)?;
    anyhow::ensure!(&dhdr[0..4] == b"data", "missing data chunk");
    let payload = u64::from_le_bytes(dhdr[4..12].try_into().unwrap()) as usize - 12;
    let blocks = payload / (BLOCK * 2);
    let n_bytes = (sample_count / 8) as usize;
    let mut l = Vec::with_capacity(n_bytes);
    let mut r = Vec::with_capacity(n_bytes);
    let mut buf = vec![0u8; BLOCK];
    for b in 0..blocks {
        f.read_exact(&mut buf)?;
        let take = BLOCK.min(n_bytes.saturating_sub(b * BLOCK));
        if bits == 1 {
            l.extend(buf[..take].iter().map(|x| x.reverse_bits()));
        } else {
            l.extend_from_slice(&buf[..take]);
        }
        f.read_exact(&mut buf)?;
        if bits == 1 {
            r.extend(buf[..take].iter().map(|x| x.reverse_bits()));
        } else {
            r.extend_from_slice(&buf[..take]);
        }
    }
    Ok((fs, l, r))
}

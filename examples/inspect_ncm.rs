//! 调试用：解析 NCM 文件并检查解密结果是否为合法 FLAC。
//!
//! 运行方式：
//! ```bash
//! cargo run --example inspect_ncm -- <输入.ncm> [输出.bin]
//! ```

use ncmmiao::{AppError, Ncmfile};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

fn hex(data: &[u8], limit: usize) -> String {
    data.iter()
        .take(limit)
        .map(|b| format!("{:02x}", b))
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_streaminfo(payload: &[u8]) {
    if payload.len() < 34 {
        println!("    STREAMINFO 长度不足: {}", payload.len());
        return;
    }
    let min_block = u16::from_be_bytes([payload[0], payload[1]]);
    let max_block = u16::from_be_bytes([payload[2], payload[3]]);
    let min_frame = (payload[4] as u32) << 16 | (payload[5] as u32) << 8 | payload[6] as u32;
    let max_frame = (payload[7] as u32) << 16 | (payload[8] as u32) << 8 | payload[9] as u32;
    let packed = u64::from_be_bytes([
        payload[10],
        payload[11],
        payload[12],
        payload[13],
        payload[14],
        payload[15],
        payload[16],
        payload[17],
    ]);
    let sample_rate = (packed >> 44) & 0xFFFFF;
    let channels = ((packed >> 41) & 0x7) + 1;
    let bits = ((packed >> 36) & 0x1F) + 1;
    let total_samples = packed & 0xF_FFFF_FFFF;
    println!(
        "    STREAMINFO: block={}..{}, frame_size={}..{}, sample_rate={}, channels={}, bits={}, total_samples={}",
        min_block, max_block, min_frame, max_frame, sample_rate, channels, bits, total_samples
    );
    println!("    md5: {}", hex(&payload[18..34], 16));
}

fn inspect_flac(data: &[u8]) {
    if data.len() < 4 || &data[..4] != b"fLaC" {
        println!("  [不是 FLAC] 开头 16 字节: {}", hex(data, 16));
        let ascii: String = data
            .iter()
            .take(64)
            .map(|&b| {
                if (32..=126).contains(&b) {
                    b as char
                } else {
                    '.'
                }
            })
            .collect();
        println!("  ASCII: {}", ascii);
        return;
    }
    println!("  [FLAC] 文件头正确");
    let mut pos = 4usize;
    loop {
        if pos + 4 > data.len() {
            println!("  metadata 解析越界 pos={}", pos);
            return;
        }
        let header = data[pos];
        let last = header & 0x80 != 0;
        let block_type = header & 0x7F;
        let len =
            (data[pos + 1] as usize) << 16 | (data[pos + 2] as usize) << 8 | data[pos + 3] as usize;
        println!(
            "  metadata block type={} len={} last={} pos={}",
            block_type, len, last, pos
        );
        let payload_start = pos + 4;
        let payload_end = payload_start + len;
        if payload_end > data.len() {
            println!(
                "  block 数据越界! payload_end={} file_len={}",
                payload_end,
                data.len()
            );
            return;
        }
        if block_type == 0 {
            parse_streaminfo(&data[payload_start..payload_end]);
        }
        if block_type == 4 {
            // VORBIS_COMMENT
            let vc = &data[payload_start..payload_end];
            if vc.len() >= 8 {
                let vendor_len = u32::from_le_bytes([vc[0], vc[1], vc[2], vc[3]]) as usize;
                if 4 + vendor_len + 4 <= vc.len() {
                    let vendor = String::from_utf8_lossy(&vc[4..4 + vendor_len]);
                    let cnt = u32::from_le_bytes([
                        vc[4 + vendor_len],
                        vc[5 + vendor_len],
                        vc[6 + vendor_len],
                        vc[7 + vendor_len],
                    ]);
                    println!("    VORBIS vendor={:?} comments={}", vendor, cnt);
                }
            }
        }
        pos = payload_end;
        if last {
            break;
        }
    }
    println!("  音频帧起点 pos={}, 剩余 {} 字节", pos, data.len() - pos);
    if pos + 16 <= data.len() {
        println!("  首帧开头 16 字节: {}", hex(&data[pos..pos + 16], 16));
        let sync = u16::from_be_bytes([data[pos], data[pos + 1]]);
        println!("  首帧 sync=0x{:04x} (期望 0xFFF8/0xFFF9)", sync);
    }
}

fn main() -> Result<(), AppError> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("用法: inspect_ncm <输入.ncm> [输出.bin]");
        std::process::exit(2);
    }
    let input = &args[1];
    let mut ncm = Ncmfile::new(input)?;
    println!("== {} (size={}) ==", input, ncm.size);

    match ncm.get_music_info() {
        Ok(info) => {
            println!("meta: {}", info);
        }
        Err(e) => println!("读取 meta 失败: {}", e),
    }
    match ncm.get_pic() {
        Ok(pic) => println!("封面长度: {}", pic.len()),
        Err(e) => println!("读取封面失败: {}", e),
    }
    let data = ncm.get_music_data(None, Arc::new(AtomicBool::new(false)))?;
    println!("解密后长度: {}", data.len());
    inspect_flac(&data);

    if args.len() >= 3 {
        let mut f = std::fs::File::create(&args[2]).map_err(|_| AppError::FileWriteError)?;
        f.write_all(&data).map_err(|_| AppError::FileWriteError)?;
        println!("已写出: {}", args[2]);
    }
    Ok(())
}

use crate::apperror::AppError;
use crate::cipher::{self, NEW_KEY_CORE, NEW_KEY_META};
use crate::{Ncmfile, Signal};
use base64::{self, Engine};
use crossbeam_channel::SendError;
use id3::TagLike;
use log::{debug, info, trace, warn};
use metaflac::Tag as FlacTag;
use metaflac::block::PictureType;
use serde_json::{self, Value};
use std::fs::File;
use std::io::{Cursor, Read, Seek, Write};
use std::path::Path;
use std::str::from_utf8;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(crate) struct Messager<T>(pub(crate) Option<crossbeam_channel::Sender<T>>);

impl<T> Messager<T> {
    fn send(&self, msg: T) -> Result<(), SendError<T>> {
        if let Some(sender) = &self.0 {
            sender.send(msg)
        } else {
            Ok(())
        }
    }
}
/// 解析出的 meta 信息：原始 JSON 字符串与结构化对象
struct MetaInfo {
    raw: String,
    value: Value,
}

impl Ncmfile {
    /// 读取 4 字节小端无符号整数（文件损坏或不足 4 字节时报错）
    fn read_u32(&mut self) -> Result<u32, AppError> {
        let buf = self.seekread(4)?;
        Ok(u32::from_le_bytes(
            buf.try_into().map_err(|_| AppError::FileDataError)?,
        ))
    }

    /// 将游标定位到 RC4 密钥长度字段（seek 回文件头并跳过 magic 与 2 字节 gap）
    fn seek_to_key(&mut self) -> Result<(), AppError> {
        self.seek(std::io::SeekFrom::Start(0))?;
        self.skip(8)?;
        self.skip(2)?;
        Ok(())
    }

    /// 读取并解析 RC4 密钥（调用后游标位于 meta_length 字段）
    fn read_key(&mut self) -> Result<Vec<u8>, AppError> {
        self.seek_to_key()?;
        let key_length = self.read_u32()? as u64;
        let mut key_data = self.seekread(key_length)?;
        cipher::parse_key(&mut key_data[..]);
        let key_data = cipher::aes128_to_slice(&NEW_KEY_CORE, &key_data)?;
        let mut key_data = cipher::unpad(&key_data[..]);
        if key_data.len() < 17 {
            return Err(AppError::FileDataError);
        }
        key_data.drain(..17);
        Ok(key_data)
    }

    /// 跳过 RC4 密钥（调用后游标位于 meta_length 字段）
    fn skip_key(&mut self) -> Result<(), AppError> {
        self.seek_to_key()?;
        let key_length = self.read_u32()? as u64;
        self.skip(key_length)?;
        Ok(())
    }

    /// 跳过 meta 数据及其后的固定 4+5 字节（调用后游标位于 image_length 字段）
    fn skip_meta(&mut self) -> Result<(), AppError> {
        let meta_length = self.read_u32()? as u64;
        self.skip(meta_length)?;
        // meta 数据后为固定区域：4 字节 + 5 字节保留，跳到图片长度字段
        self.skip(4)?;
        self.skip(5)?;
        Ok(())
    }

    /// 读取 meta 数据并解密为 JSON（调用后游标位于 image_length 字段）
    fn read_meta(&mut self) -> Result<MetaInfo, AppError> {
        let meta_length = self.read_u32()? as u64;
        let mut meta_data = self.seekread(meta_length)?;

        for item in &mut meta_data {
            *item ^= 0x63;
        }
        // meta 数据前 22 字节为固定信息（"music" 标识与长度等），跳过
        let base64_data = meta_data.get(22..).ok_or(AppError::CannotReadMetaInfo)?;
        let mut decode_data = Vec::<u8>::new();
        if base64::engine::general_purpose::STANDARD
            .decode_vec(base64_data, &mut decode_data)
            .is_err()
        {
            return Err(AppError::CannotReadMetaInfo);
        }
        let aes_data = cipher::aes128_to_slice(&NEW_KEY_META, &decode_data)?;
        let unpadded = cipher::unpad(&aes_data);
        let raw = match from_utf8(unpadded.get(6..).ok_or(AppError::CannotReadMetaInfo)?) {
            Ok(o) => o.to_owned(),
            Err(_) => return Err(AppError::CannotReadMetaInfo),
        };
        debug!("json_data: {}", raw);
        let value: Value = match serde_json::from_str(&raw) {
            Ok(o) => o,
            Err(_) => return Err(AppError::CannotReadMetaInfo),
        };
        debug!("{}", value);

        // meta 数据后为固定区域：4 字节 + 5 字节保留，跳到图片长度字段
        self.skip(4)?;
        self.skip(5)?;
        Ok(MetaInfo { raw, value })
    }

    /// 读取封面数据（调用后游标位于音乐数据处）
    fn read_cover(&mut self) -> Result<Vec<u8>, AppError> {
        let image_length = self.read_u32()? as u64;
        self.seekread(image_length)
    }

    /// 跳过封面数据（调用后游标位于音乐数据处）
    fn skip_cover(&mut self) -> Result<(), AppError> {
        let image_length = self.read_u32()? as u64;
        self.skip(image_length)?;
        Ok(())
    }

    /// 解密剩余音乐数据，并按字节发送进度信号（0.0~1.0）
    fn decrypt_music(
        &mut self,
        key_data: &[u8],
        sender: &Messager<Signal>,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, AppError> {
        let decrypt_table = cipher::build_decrypt_table(key_data);

        let _ = sender.send(Signal::Decrypt(0.0));

        let remaining = self.size.saturating_sub(
            self.reader
                .stream_position()
                .map_err(AppError::FileReadError)?,
        );
        // 按字节统计进度：progress = 已解密字节数 / 音乐数据总字节数（0.0~1.0）
        let total = remaining.max(1);
        let mut processed: u64 = 0;
        let mut last_percent: u8 = 0;
        let mut music_data = Vec::with_capacity(remaining as usize);
        let mut chunk = vec![0u8; 0x8000];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(AppError::Cancelled);
            }
            let n = self
                .reader
                .read(&mut chunk)
                .map_err(AppError::FileReadError)?;
            if n == 0 {
                break;
            }

            // 按整体偏移解密：BufReader 在内部缓冲不足以填满 chunk 时会返回短读
            // （例如读完封面后缓冲区还剩零头），必须保证扰动表索引与分块方式无关
            cipher::decrypt_in_place(&decrypt_table, &mut chunk[..n], processed);
            music_data.extend_from_slice(&chunk[..n]);
            processed += n as u64;

            // 仅在整百分比变化时发送进度，避免大文件产生过多消息
            let percent = (processed * 100 / total) as u8;
            if percent != last_percent {
                last_percent = percent;
                let _ = sender.send(Signal::Decrypt(percent as f64 / 100.0));
            }
        }
        let _ = sender.send(Signal::Decrypt(1.0));
        Ok(music_data)
    }

    /// 读取音乐文件头信息，返回原始 JSON 字符串
    /// 会自动移动游标
    pub fn get_music_info(&mut self) -> Result<String, AppError> {
        trace!("读取音乐信息");
        self.skip_key()?;
        let meta = self.read_meta()?;
        Ok(meta.raw)
    }
    /// 获取图片数据
    /// 会自动移动游标
    pub fn get_pic(&mut self) -> Result<Vec<u8>, AppError> {
        trace!("获取图片数据");
        self.skip_key()?;
        self.skip_meta()?;
        self.read_cover()
    }
    /// 获取解密后的音乐数据，需配合音乐信息中的格式来知晓文件后缀
    /// 会自动移动游标
    pub fn get_music_data(
        &mut self,
        tx: Option<crossbeam_channel::Sender<Signal>>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<u8>, AppError> {
        let sender = Messager(tx);
        let _ = sender.send(Signal::Start);
        let key_data = self.read_key()?;
        let _ = sender.send(Signal::GetMetaInfo);
        self.skip_meta()?;
        let _ = sender.send(Signal::GetCover);
        self.skip_cover()?;
        self.decrypt_music(&key_data, &sender, cancel.as_ref())
    }

    /// 解密但不保存文件，直接返回解密后的音乐字节。
    pub fn dump(
        &mut self,
        tx: Option<crossbeam_channel::Sender<Signal>>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<u8>, AppError> {
        let sender = Messager(tx);
        self.parse_and_decrypt(&sender, cancel.as_ref())
    }

    /// 解析 RC4 密钥与 meta 信息，返回 (key_data, format)。
    /// 调用后游标位于 image_length 字段。
    fn parse_meta(&mut self) -> Result<(Vec<u8>, String), AppError> {
        let key_data = self.read_key()?;
        let meta = self.read_meta()?;
        let format = meta
            .value
            .get("format")
            .and_then(|v| v.as_str())
            .ok_or(AppError::CannotReadMetaInfo)?
            .to_string();
        Ok((key_data, format))
    }

    /// 解析 ncm 文件并解密音乐数据，期间发送进度信号，返回解密后的音乐字节。
    pub(crate) fn parse_and_decrypt(
        &mut self,
        sender: &Messager<Signal>,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, AppError> {
        let _ = sender.send(Signal::Start);
        let (key_data, _) = self.parse_meta()?;
        let _ = sender.send(Signal::GetMetaInfo);

        let _ = sender.send(Signal::GetCover);
        self.skip_cover()?;

        self.decrypt_music(&key_data, sender, cancel)
    }

    /// 全自动的解密函数
    pub fn dump_to_file(
        &mut self,
        outputdir: &Path,
        tx: Option<crossbeam_channel::Sender<Signal>>,
        force_save: bool,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), AppError> {
        let sender = Messager(tx);
        let _ = sender.send(Signal::Start);
        let (key_data, format) = self.parse_meta()?;
        let _ = sender.send(Signal::GetMetaInfo);

        // 先构造输出路径并做保护性检查（在读取封面/解密之前快速失败）
        trace!("拼接文件路径");
        let path = {
            let output_filename = format!("{}.{}", self.get_filename(), format);
            debug!("文件名：{}", output_filename.as_str());
            outputdir.join(output_filename)
        };
        debug!("文件路径: {:?}", path);

        if !force_save && Path::new(&path).exists() {
            return Err(AppError::ProtectFile);
        }

        let _ = sender.send(Signal::GetCover);
        let cover_data = self.read_cover()?;
        let music_data = self.decrypt_music(&key_data, &sender, cancel.as_ref())?;

        let _ = sender.send(Signal::Save);

        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .ok_or(AppError::CannotReadMetaInfo)?;

        // 根据格式分别嵌入封面
        match extension {
            "flac" => {
                // 读取原标签后，剩余切片从首个音频帧开始，避免重复写入 FLAC 文件头。
                let mut audio_frames = &music_data[..];
                let mut tag =
                    FlacTag::read_from(&mut audio_frames).map_err(|_| AppError::CoverCannotSave)?;
                tag.add_picture(
                    "image/jpeg".to_string(),
                    PictureType::CoverFront,
                    cover_data,
                );
                let mut file = File::create(&path).map_err(|_| AppError::FileWriteError)?;
                tag.write_to(&mut file)
                    .map_err(|_| AppError::CoverCannotSave)?;
                file.write_all(audio_frames)
                    .map_err(|_| AppError::FileWriteError)?;
            }
            "mp3" => {
                // 定位原始音频数据的起点：若数据开头已有 ID3v2 标签则跳过，
                // 避免重复写入标签导致文件被破坏
                let mut audio_cursor = Cursor::new(&music_data[..]);
                let audio_start = if id3::Tag::skip(&mut audio_cursor).unwrap_or(false) {
                    audio_cursor.position() as usize
                } else {
                    0
                };

                // 尝试读取已有标签；如果文件原本没有标签，则新建一个
                let mut tag = match id3::Tag::read_from2(Cursor::new(&music_data[..])) {
                    Ok(tag) => tag,
                    Err(_) => id3::Tag::new(), // 没有标签或读取失败时，创建空标签
                };
                // 构造封面帧（Picture）
                let picture = id3::frame::Picture {
                    mime_type: "image/jpeg".to_string(),
                    picture_type: id3::frame::PictureType::CoverFront,
                    description: String::new(),
                    data: cover_data,
                };
                // 将封面帧加入标签
                tag.add_frame(picture);

                // 先写标签，再追加原始音频数据
                let mut file = File::create(&path).map_err(|_| AppError::FileWriteError)?;
                tag.write_to(&mut file, id3::Version::Id3v24)
                    .map_err(|_| AppError::CoverCannotSave)?;
                file.write_all(&music_data[audio_start..])
                    .map_err(|_| AppError::FileWriteError)?;
            }
            // "mp4" | "m4a" | "m4b" | "m4r" | "m4v" => {
            //     let mut cursor = Cursor::new(&music_data[..]);
            //     let mut tag =
            //         Mp4Tag::read_from(&mut cursor).map_err(|_| AppError::CoverCannotSave)?;
            //     tag.set_artwork(Img::jpeg(cover_data));
            //     let mut file = File::create(&path).map_err(|_| AppError::FileWriteError)?;
            //     tag.write_to(&mut file)
            //         .map_err(|_| AppError::CoverCannotSave)?;
            //     file.write_all(&music_data)
            //         .map_err(|_| AppError::FileWriteError)?;
            // }
            _ => {
                let mut file = File::create(&path).map_err(|_| AppError::FileWriteError)?;
                file.write_all(&music_data)
                    .map_err(|_| AppError::FileWriteError)?;
            }
        }

        info!(
            "[{}] 文件已保存到: {}",
            self.get_filename(),
            path.to_str().ok_or(AppError::SaveError)?
        );
        if format.as_str() == "m4a" {
            warn!(
                "[{}] 该文件编码为 AAC 格式，大多数播放器无法播放",
                self.get_filename()
            );
        }
        info!("[{}]解密成功", self.get_filename());
        let _ = sender.send(Signal::End);
        Ok(())
    }
}

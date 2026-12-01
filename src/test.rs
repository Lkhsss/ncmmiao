#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicBool};

    use crate::{ncmdump::Messager, *};

    const NCM_FILE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test/See You Again - Wiz Khalifa,Charlie Puth.ncm"
    );

    #[test]
    fn valid_magic_header() {
        assert!(Ncmfile::is_ncm(b"CTENFDAM").is_ok());
        assert!(matches!(
            Ncmfile::is_ncm(b"NOTHEAD!"),
            Err(AppError::NotNcmFile)
        ));
        assert!(matches!(Ncmfile::is_ncm(&[]), Err(AppError::NotNcmFile)));
    }

    #[test]
    fn dump_reports_byte_progress() {
        use crossbeam_channel::unbounded;

        let mut ncm = Ncmfile::new(NCM_FILE).expect("测试 ncm 文件应当可以打开");

        let (tx, rx) = unbounded::<Signal>();
        let cancel = Arc::new(AtomicBool::new(false));
        let bytes = ncm.dump(Some(tx), cancel).expect("解密应当成功");
        assert!(!bytes.is_empty(), "解密结果不应为空");

        // dump 不保存文件，只发送解析/解密相关的进度信号（无 Save/End）
        let mut saw_start = false;
        let mut progress = Vec::new();
        for s in rx.try_iter() {
            match s {
                Signal::Start => saw_start = true,
                Signal::Decrypt(p) => progress.push(p),
                _ => {}
            }
        }

        assert!(saw_start, "应当收到 Start 信号");
        assert!(!progress.is_empty(), "应当收到至少一条进度信号");
        assert_eq!(progress.first(), Some(&0.0), "进度应从 0.0 开始");
        assert_eq!(progress.last(), Some(&1.0), "进度应以 1.0 结束");
        for pair in progress.windows(2) {
            assert!(pair[1] >= pair[0], "进度应当单调不减: {progress:?}");
        }
        assert!(
            progress.iter().all(|&p| (0.0..=1.0).contains(&p)),
            "进度值应在 0.0~1.0 之间: {progress:?}"
        );
    }

    #[test]
    fn dump_to_file_saves_output() {
        use crossbeam_channel::unbounded;

        let mut ncm = Ncmfile::new(NCM_FILE).expect("测试 ncm 文件应当可以打开");

        let (tx, _rx) = unbounded::<Signal>();
        let cancel = Arc::new(AtomicBool::new(false));
        let outdir = std::env::temp_dir().join("ncmmiao_dump_to_file_test");
        std::fs::create_dir_all(&outdir).expect("创建临时输出目录");
        ncm.dump_to_file(&outdir, Some(tx), true, cancel)
            .expect("解密保存应当成功");

        // 输出目录下应生成解密后的文件
        let files = std::fs::read_dir(&outdir)
            .expect("读取输出目录")
            .filter_map(Result::ok)
            .count();
        assert!(files > 0, "输出目录应当包含解密文件");
    }

    #[test]
    fn get_pic_and_get_music_data_consistent_with_parse_and_decrypt() {
        use crossbeam_channel::unbounded;

        // 基准：parse_and_decrypt 的结果（已验证正确）
        let mut ncm = Ncmfile::new(NCM_FILE).expect("测试 ncm 文件应当可以打开");
        let (tx, _rx) = unbounded::<Signal>();
        let cancel = Arc::new(AtomicBool::new(false));
        let music_base = ncm
            .parse_and_decrypt(&Messager(Some(tx)), cancel.as_ref())
            .expect("解析与解密应当成功");
        assert!(!music_base.is_empty(), "音乐数据不应为空");

        // get_pic 独立解析应返回非空封面
        let mut ncm = Ncmfile::new(NCM_FILE).expect("测试 ncm 文件应当可以打开");
        let pic = ncm.get_pic().expect("获取封面应当成功");
        assert!(!pic.is_empty(), "封面数据不应为空");

        // get_music_data 独立解析应与 parse_and_decrypt 的音乐一致
        let mut ncm = Ncmfile::new(NCM_FILE).expect("测试 ncm 文件应当可以打开");
        let (tx, _rx) = unbounded::<Signal>();
        let cancel = Arc::new(AtomicBool::new(false));
        let music = ncm
            .get_music_data(Some(tx), cancel)
            .expect("获取音乐应当成功");
        assert_eq!(music, music_base, "音乐数据应一致");
    }

    #[test]
    fn get_music_info_returns_original_json() {
        let mut ncm = Ncmfile::new(NCM_FILE).expect("测试 ncm 文件应当可以打开");
        let info = ncm.get_music_info().expect("获取音乐信息应当成功");
        let value: serde_json::Value =
            serde_json::from_str(&info).expect("返回的 JSON 应可重新解析");
        assert!(value.get("format").is_some(), "应包含 format 字段");
    }

    #[test]
    fn seekread_short_read_and_skip_past_eof() {
        use std::io::SeekFrom;

        let mut ncm = Ncmfile::new(NCM_FILE).expect("测试 ncm 文件应当可以打开");
        let size = ncm.size;

        // 越过文件末尾后读取不应 panic，应返回空
        ncm.skip(size + 100).expect("越过 EOF 的 skip 应成功");
        assert!(ncm.seekread(10).expect("读取应成功").is_empty());

        // 恰好剩余指定长度时应读到完整数据（回归 rest_len == length 分支）
        ncm.seek(SeekFrom::Start(size - 4)).expect("seek 应成功");
        assert_eq!(ncm.seekread(4).expect("读取应成功").len(), 4);

        // 请求长度超过剩余字节时应短读
        ncm.seek(SeekFrom::Start(size - 4)).expect("seek 应成功");
        assert_eq!(ncm.seekread(100).expect("读取应成功").len(), 4);
    }

    #[test]
    fn getters_are_order_independent() {
        use crossbeam_channel::unbounded;

        // 先调用 get_music_data（读到文件末尾，游标落在 EOF），
        // 再调用 get_pic / get_music_info，验证它们都会自动归位到文件头重新解析
        let mut ncm = Ncmfile::new(NCM_FILE).expect("测试 ncm 文件应当可以打开");
        let (tx, _rx) = unbounded::<Signal>();
        let cancel = Arc::new(AtomicBool::new(false));
        let music = ncm
            .get_music_data(Some(tx), cancel)
            .expect("获取音乐应当成功");
        assert!(!music.is_empty(), "音乐数据不应为空");

        let pic = ncm.get_pic().expect("游标在 EOF 时 get_pic 应自动归位");
        assert!(!pic.is_empty(), "封面数据不应为空");

        let info = ncm
            .get_music_info()
            .expect("游标在 EOF 时 get_music_info 应自动归位");
        assert!(!info.is_empty(), "音乐信息不应为空");
    }
}

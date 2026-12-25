//! Счёт записей на диски машины (ADR-0023) — `StatusAnswer.disk_writes`.

use std::path::Path;

/// Записи и discard на все `vd*` из каталога `sys_block` — завершённые и в полёте. `Err` — счёт неизвестен.
pub fn writes(sys_block: &Path) -> Result<u64, String> {
    let failed = |path: &Path, why: &dyn std::fmt::Display| format!("{}: {why}", path.display());
    let (mut disks, mut total) = (0, 0);
    for entry in std::fs::read_dir(sys_block).map_err(|e| failed(sys_block, &e))? {
        let entry = entry.map_err(|e| failed(sys_block, &e))?;
        if !entry.file_name().as_encoded_bytes().starts_with(b"vd") {
            continue;
        }
        // Номера полей — с нуля. Сначала `inflight`: запрос, завершившийся между чтениями, так посчитан дважды, а в
        // обратном порядке не посчитан вовсе, и число могло бы совпасть с прежним после новой записи.
        for (name, fields) in [("inflight", &[1][..]), ("stat", &[4, 11])] {
            let path = entry.path().join(name);
            let text = std::fs::read_to_string(&path).map_err(|e| failed(&path, &e))?;
            let words: Vec<&str> = text.split_whitespace().collect();
            for &at in fields {
                let count = words.get(at).and_then(|word| word.parse::<u64>().ok());
                total += count.ok_or_else(|| failed(&path, &format_args!("не разобрана строка {text:?}")))?;
            }
        }
        disks += 1;
    }
    // Ноль без единого диска читался бы как «диски не менялись».
    if disks == 0 {
        return Err(failed(sys_block, &"нет ни одного диска vd*"));
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    /// Свой каталог вместо `/sys/block`.
    struct Sys(PathBuf);

    impl Sys {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("lazarus-disks-{}-{name}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        /// Поля `stat` и `inflight`, не входящие в счёт, заняты числами, которые его испортили бы.
        fn disk(&self, name: &str, writes: u64, discards: u64, inflight: u64) {
            let dir = self.0.join(name);
            fs::create_dir_all(&dir).unwrap();
            let stat = format!(" 1000 1001 1002 1003 {writes} 1005 1006 1007 1008 1009 1010 {discards} 1012 1013\n");
            fs::write(dir.join("stat"), stat).unwrap();
            fs::write(dir.join("inflight"), format!("    1000    {inflight}\n")).unwrap();
        }
    }

    impl Drop for Sys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sums_writes_discards_and_inflight_of_virtio_disks_only() {
        let sys = Sys::new("sum");
        sys.disk("vda", 1, 20, 300);
        sys.disk("vdb", 4000, 50_000, 600_000);
        for other in ["pmem0", "loop0", "ram0", "zram0"] {
            sys.disk(other, 7, 7, 7);
        }
        assert_eq!(writes(&sys.0), Ok(654_321));
    }

    #[test]
    fn anything_unread_makes_the_count_unknown() {
        let sys = Sys::new("broken");
        assert!(writes(&sys.0).unwrap_err().contains("нет ни одного диска"));
        sys.disk("vda", 1, 2, 3);
        for (file, text) in
            [("stat", "1 2 3 4 5 6 7 8 9 10 11"), ("stat", "1 2 3 4 x 6 7 8 9 10 11 12"), ("inflight", "")]
        {
            sys.disk("vdb", 1, 2, 3);
            fs::write(sys.0.join("vdb").join(file), text).unwrap();
            let why = writes(&sys.0).unwrap_err();
            assert!(why.contains("vdb") && why.contains(file), "{why}");
        }
        fs::remove_file(sys.0.join("vdb/inflight")).unwrap();
        assert!(writes(&sys.0).unwrap_err().contains("inflight"));
        assert!(writes(&sys.0.join("none")).unwrap_err().contains("none"));
    }

    /// Файлы — каналы: писатель отдаёт `stat` только после того, как прочитан `inflight`.
    #[test]
    fn reads_inflight_before_stat() {
        let sys = Sys::new("order");
        let dir = sys.0.join("vda");
        fs::create_dir(&dir).unwrap();
        let (stat, inflight) = (dir.join("stat"), dir.join("inflight"));
        let made = Command::new("mkfifo").args([&stat, &inflight]).status().expect("тесту нужна программа mkfifo");
        assert!(made.success());
        thread::spawn(move || {
            fs::write(inflight, "0 1").unwrap();
            fs::write(stat, "0 0 0 0 2 0 0 0 0 0 0 4").unwrap();
        });
        let (said, heard) = mpsc::channel();
        let at = sys.0.clone();
        thread::spawn(move || said.send(writes(&at)));
        assert_eq!(heard.recv_timeout(Duration::from_secs(5)).expect("stat прочитан раньше inflight"), Ok(7));
    }
}

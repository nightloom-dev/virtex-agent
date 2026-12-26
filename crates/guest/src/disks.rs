//! Счёт записей на диски машины (ADR-0023) — `StatusAnswer.disk_writes`.

use std::path::Path;

/// Сколько раз читаются счётчики диска в поисках двух одинаковых чтений подряд.
const ATTEMPTS: usize = 8;

/// Записи и discard на все `vd*` из каталога `sys_block` — завершённые и в полёте. `Ok(None)` — под записями диск не
/// дал двух одинаковых чтений подряд: счёта сейчас нет, но ничего не сломано. `Err` — счёт неизвестен из-за поломки.
pub fn writes(sys_block: &Path) -> Result<Option<u64>, String> {
    let failed = |path: &Path, why: &dyn std::fmt::Display| format!("{}: {why}", path.display());
    let (mut disks, mut total) = (0, Some(0));
    for entry in std::fs::read_dir(sys_block).map_err(|e| failed(sys_block, &e))? {
        let entry = entry.map_err(|e| failed(sys_block, &e))?;
        if !entry.file_name().as_encoded_bytes().starts_with(b"vd") {
            continue;
        }
        // Остальные диски читаются и после несошедшегося: поломка на них не должна остаться без причины.
        let count = settled(&entry.path())?;
        total = total.zip(count).map(|(total, count)| total + count);
        disks += 1;
    }
    // Ноль без единого диска читался бы как «диски не менялись».
    if disks == 0 {
        return Err(failed(sys_block, &"нет ни одного диска vd*"));
    }
    Ok(total)
}

/// Счёт одного диска. Запрос, завершившийся между чтениями `inflight` и `stat`, посчитан дважды, и следующая запись
/// вернула бы то же число. Два одинаковых чтения подряд значат, что между ними ничего не завершилось и сумма точная.
fn settled(disk: &Path) -> Result<Option<u64>, String> {
    let mut last = counters(disk)?;
    for _ in 1..ATTEMPTS {
        let next = counters(disk)?;
        if next == last {
            return Ok(Some(next.iter().sum()));
        }
        last = next;
    }
    Ok(None)
}

/// Записи в полёте, завершённые записи и discard — за одно чтение.
fn counters(disk: &Path) -> Result<[u64; 3], String> {
    let mut counters = [0; 3];
    let mut into = counters.iter_mut();
    // Номера полей — с нуля.
    for (name, fields) in [("inflight", &[1][..]), ("stat", &[4, 11])] {
        let path = disk.join(name);
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let words: Vec<&str> = text.split_whitespace().collect();
        for (&at, counter) in fields.iter().zip(&mut into) {
            let count = words.get(at).and_then(|word| word.parse().ok());
            *counter = count.ok_or_else(|| format!("{}: не разобрана строка {text:?}", path.display()))?;
        }
    }
    Ok(counters)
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
        assert_eq!(writes(&sys.0), Ok(Some(654_321)));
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

    /// Счёт диска, файлы которого — каналы: каждое следующее чтение получает следующую тройку «в полёте, записи,
    /// discard». Прочитано троек больше, чем дано, — тест не дождётся ответа.
    fn read_in_turn(name: &str, reads: Vec<[u64; 3]>) -> Result<Option<u64>, String> {
        let sys = Sys::new(name);
        let dir = sys.0.join("vda");
        fs::create_dir(&dir).unwrap();
        let (stat, inflight) = (dir.join("stat"), dir.join("inflight"));
        let made = Command::new("mkfifo").args([&stat, &inflight]).status().expect("тесту нужна программа mkfifo");
        assert!(made.success());
        thread::spawn(move || {
            for [flying, writes, discards] in reads {
                fs::write(&inflight, format!("0 {flying}")).unwrap();
                fs::write(&stat, format!("0 0 0 0 {writes} 0 0 0 0 0 0 {discards}")).unwrap();
            }
        });
        let (said, heard) = mpsc::channel();
        let at = sys.0.clone();
        thread::spawn(move || said.send(writes(&at)));
        heard.recv_timeout(Duration::from_secs(5)).expect("счётчики читаются не так, как их отдают")
    }

    #[test]
    fn a_request_completed_between_reads_is_counted_once() {
        // Запрос в полёте при первом чтении `inflight` и уже завершён при чтении `stat`.
        assert_eq!(read_in_turn("write", vec![[1, 3, 4], [0, 3, 4], [0, 3, 4]]), Ok(Some(7)));
        // Изменились только завершённые записи или только discard — чтения тоже разные.
        assert_eq!(read_in_turn("stat", vec![[0, 3, 4], [0, 5, 4], [0, 5, 4]]), Ok(Some(9)));
        assert_eq!(read_in_turn("discard", vec![[0, 3, 4], [0, 3, 6], [0, 3, 6]]), Ok(Some(9)));
    }

    #[test]
    fn counters_that_never_settle_leave_the_count_unknown_after_eight_reads() {
        let mut reads: Vec<[u64; 3]> = (1..=8).map(|writes| [0, writes, 0]).collect();
        assert_eq!(read_in_turn("busy", reads.clone()), Ok(None));
        reads[7] = reads[6];
        assert_eq!(read_in_turn("eighth", reads), Ok(Some(7)));
    }
}

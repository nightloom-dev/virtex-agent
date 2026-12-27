//! Учёт эпох (ADR-0004, ADR-0013): какие пакеты очереди принадлежат какой эпохе и что можно выпустить. Без ввода-вывода.
//!
//! Обвязка отдаёт сюда каждый `packet_id` в порядке очереди и вызовы `Guard`, а обратно получает verdict или код отказа.
//! `packet_id` — u32 и переполняется, поэтому учёт номера не сравнивает и не вычитает: пакеты считаются по одному, а номер
//! только запоминается как граница. Сравнение через перенос при пакетном verdict делает ядро (`nfq_id_after`, сверено чтением
//! `net/netfilter/nfnetlink_queue.c` v6.18, 6.18.44 и гостевого 6.18.66; живым прогоном перенос не проверен).
//!
//! Перезапуск агента — это новый `Ledger`: удержанное ядро отбросило вместе с сокетом.

use std::collections::VecDeque;

use contracts::lazarus::StatusAnswer;
use tonic::Code;

/// Что выпустить по `Release` или `Promote`.
#[derive(Debug, PartialEq, Eq)]
pub struct Verdict {
    /// Пакетный verdict: выпустить всё по этот `packet_id` включительно. `None` — выпускать нечего.
    pub upto: Option<u32>,
    pub released: u32,
}

/// Пакеты, пришедшие подряд: сколько их и номер последнего.
#[derive(Debug, Default, Clone, Copy)]
struct Batch {
    last: Option<u32>,
    count: u32,
}

#[derive(Debug)]
pub struct Ledger {
    term: u64,
    sealed: u64,
    released: u64,
    /// Запечатанные и не выпущенные эпохи по возрастанию.
    epochs: VecDeque<(u64, Batch)>,
    unsealed: Batch,
    /// Почему агент не держит вывод; `None` — держит.
    fault: Option<String>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new()
    }
}

impl Ledger {
    /// Старт агента: пока обвязка не сказала `armed`, вызовы `Guard` отвечают `UNAVAILABLE`.
    pub fn new() -> Self {
        Self {
            term: 0,
            sealed: 0,
            released: 0,
            epochs: VecDeque::new(),
            unsealed: Batch::default(),
            fault: Some("the queue and the rule are not up yet".into()),
        }
    }

    /// Очередь и правило встали.
    pub fn armed(&mut self) {
        self.fault = None;
    }

    /// Очередь или правило не держат вывод. Эпохи и незапечатанное забываются, `term` остаётся: пересозданная очередь
    /// нумерует пакеты заново, и старая граница выпустила бы новые незапечатанные.
    ///
    /// Очередь пересоздана — только новый `Ledger` и новый процесс: пакет старой очереди, отданный в `packet` после `fail`,
    /// станет границей, под которую попадут новые номера, а новый сокет того же процесса получает прежний portid, и
    /// сообщение старой очереди может прийти в него. `armed` после `fail` годится лишь для той же очереди.
    pub fn fail(&mut self, reason: impl Into<String>) {
        self.epochs.clear();
        self.unsealed = Batch::default();
        self.fault = Some(reason.into());
    }

    /// В очереди появился пакет. `true` — это первый после границы: пора сообщить хосту.
    pub fn packet(&mut self, id: u32) -> bool {
        self.unsealed.last = Some(id);
        self.unsealed.count += 1;
        self.unsealed.count == 1
    }

    /// Хук virtax: учёт не меняется, всё удержанное остаётся. `true` — есть незапечатанное, и о нём надо сообщить хосту:
    /// после старта из точки хост может быть другим.
    pub fn hook(&self) -> bool {
        self.unsealed.count > 0
    }

    /// Ставит границу эпохи и отвечает, сколько пакетов удержано до неё. Повтор той же эпохи границу не двигает.
    pub fn seal(&mut self, term: u64, epoch: u64) -> Result<u32, Code> {
        self.admit(term)?;
        if epoch < self.sealed {
            return Err(Code::FailedPrecondition);
        }
        if epoch > self.sealed {
            self.sealed = epoch;
            let batch = std::mem::take(&mut self.unsealed);
            self.epochs.push_back((epoch, batch));
        }
        Ok(self.sealed_packets())
    }

    /// Выпускает всё до границы эпохи. Чужой `term` не принимает: больший агент узнаёт только из `Seal` и `Promote`, а
    /// под ним эта эпоха не запечатана.
    pub fn release(&mut self, term: u64, epoch: u64) -> Result<Verdict, Code> {
        self.check(term)?;
        if term > self.term {
            return Err(Code::FailedPrecondition);
        }
        if epoch <= self.released {
            return Ok(Verdict { upto: None, released: 0 });
        }
        let at = self.epochs.iter().position(|&(e, _)| e == epoch);
        Ok(self.drain(at.ok_or(Code::FailedPrecondition)?, epoch))
    }

    /// Машина поднята из точки `epoch`: выпускает запечатанное, если последняя запечатанная эпоха — эта. Более новое держит.
    pub fn promote(&mut self, term: u64, epoch: u64) -> Result<Verdict, Code> {
        self.admit(term)?;
        if epoch != self.sealed {
            return Err(Code::FailedPrecondition);
        }
        Ok(match self.epochs.len().checked_sub(1) {
            Some(at) => self.drain(at, epoch),
            None => Verdict { upto: None, released: 0 },
        })
    }

    /// Ответ на `Status`; `dropped` и `boot_id` знает только обвязка.
    pub fn status(&self) -> StatusAnswer {
        StatusAnswer {
            term: self.term,
            sealed: self.sealed,
            released: self.released,
            held_packets: self.sealed_packets() + self.unsealed.count,
            unsealed_packets: self.unsealed.count,
            fault: self.fault.clone().unwrap_or_default(),
            ..Default::default()
        }
    }

    fn check(&self, term: u64) -> Result<(), Code> {
        if self.fault.is_some() {
            return Err(Code::Unavailable);
        }
        if term < self.term {
            return Err(Code::Aborted);
        }
        Ok(())
    }

    /// Для `Seal` и `Promote`: больший `term` принимается, даже если дальше эпоха не подойдёт.
    fn admit(&mut self, term: u64) -> Result<(), Code> {
        self.check(term)?;
        self.term = term;
        Ok(())
    }

    fn sealed_packets(&self) -> u32 {
        self.epochs.iter().map(|(_, batch)| batch.count).sum()
    }

    /// Выпускает эпохи по `at` включительно.
    fn drain(&mut self, at: usize, epoch: u64) -> Verdict {
        self.released = epoch;
        let mut verdict = Verdict { upto: None, released: 0 };
        for (_, batch) in self.epochs.drain(..=at) {
            verdict.upto = batch.last.or(verdict.upto);
            verdict.released += batch.count;
        }
        verdict
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTHING: Verdict = Verdict { upto: None, released: 0 };

    fn up(upto: u32, released: u32) -> Verdict {
        Verdict { upto: Some(upto), released }
    }

    fn armed() -> Ledger {
        let mut ledger = Ledger::new();
        ledger.armed();
        ledger
    }

    fn with(ids: &[u32]) -> Ledger {
        let mut ledger = armed();
        for &id in ids {
            ledger.packet(id);
        }
        ledger
    }

    fn held(ledger: &Ledger) -> (u32, u32) {
        let status = ledger.status();
        (status.held_packets, status.unsealed_packets)
    }

    #[test]
    fn repeated_seal_does_not_move_the_boundary() {
        let mut ledger = with(&[1, 2]);
        assert_eq!(ledger.seal(1, 1), Ok(2));
        ledger.packet(3);
        assert_eq!(ledger.seal(1, 1), Ok(2));
        assert_eq!(held(&ledger), (3, 1));
        assert_eq!(ledger.release(1, 1), Ok(up(2, 2)));
        assert_eq!(ledger.seal(1, 1), Ok(0));
        assert_eq!(held(&ledger), (1, 1));
    }

    #[test]
    fn smaller_term_is_aborted_and_changes_nothing() {
        let mut ledger = with(&[1]);
        ledger.seal(5, 1).unwrap();
        ledger.packet(2);
        assert_eq!(ledger.seal(4, 2), Err(Code::Aborted));
        assert_eq!(ledger.release(4, 1), Err(Code::Aborted));
        assert_eq!(ledger.promote(4, 1), Err(Code::Aborted));
        let status = ledger.status();
        assert_eq!((status.term, status.sealed, status.released), (5, 1, 0));
        assert_eq!(held(&ledger), (2, 1));
    }

    #[test]
    fn past_epoch_cannot_be_sealed_again() {
        let mut ledger = armed();
        ledger.seal(1, 3).unwrap();
        ledger.packet(1);
        assert_eq!(ledger.seal(1, 2), Err(Code::FailedPrecondition));
        assert_eq!(held(&ledger), (1, 1));
        // Больший term принимается, даже когда эпоха не подошла.
        assert_eq!(ledger.seal(2, 2), Err(Code::FailedPrecondition));
        assert_eq!(ledger.status().term, 2);
    }

    #[test]
    fn unsealed_epoch_releases_nothing() {
        let mut ledger = with(&[1]);
        assert_eq!(ledger.release(0, 1), Err(Code::FailedPrecondition));
        ledger.seal(1, 2).unwrap();
        // Пропущенная и будущая эпохи, а также term, под которым ничего не запечатывали.
        assert_eq!(ledger.release(1, 1), Err(Code::FailedPrecondition));
        assert_eq!(ledger.release(1, 3), Err(Code::FailedPrecondition));
        assert_eq!(ledger.release(2, 2), Err(Code::FailedPrecondition));
        assert_eq!(ledger.status().term, 1);
        assert_eq!(held(&ledger), (1, 0));
    }

    #[test]
    fn release_covers_earlier_epochs_and_repeats_as_success() {
        let mut ledger = with(&[1]);
        ledger.seal(1, 1).unwrap();
        ledger.packet(2);
        assert_eq!(ledger.seal(1, 2), Ok(2));
        ledger.packet(3);
        ledger.seal(1, 3).unwrap();
        assert_eq!(ledger.release(1, 2), Ok(up(2, 2)));
        assert_eq!(ledger.release(1, 2), Ok(NOTHING));
        assert_eq!(ledger.release(1, 1), Ok(NOTHING));
        assert_eq!(ledger.status().released, 2);
        assert_eq!(held(&ledger), (1, 0));
    }

    #[test]
    fn empty_epoch_holds_and_releases_nothing() {
        let mut ledger = armed();
        assert_eq!(ledger.seal(1, 1), Ok(0));
        assert_eq!(ledger.release(1, 1), Ok(NOTHING));
        assert_eq!(ledger.status().released, 1);
        // Пустая эпоха поверх невыпущенной не теряет её границу.
        ledger.packet(1);
        ledger.seal(1, 2).unwrap();
        assert_eq!(ledger.seal(1, 3), Ok(1));
        assert_eq!(ledger.release(1, 3), Ok(up(1, 1)));
    }

    #[test]
    fn failure_forgets_boundaries_of_the_old_queue() {
        let mut ledger = with(&[1]);
        ledger.seal(3, 1).unwrap();
        ledger.release(3, 1).unwrap();
        ledger.packet(2);
        ledger.seal(3, 2).unwrap();
        ledger.packet(3);
        ledger.fail("очередь закрыта");
        let status = ledger.status();
        assert_eq!((status.term, status.sealed, status.released), (3, 2, 1));
        ledger.armed();
        // Даже если номера начались снова с 1, старая граница их не выпускает.
        assert!(ledger.packet(1));
        assert_eq!(ledger.release(3, 2), Err(Code::FailedPrecondition));
        assert_eq!(ledger.promote(3, 2), Ok(NOTHING));
        assert_eq!(held(&ledger), (1, 1));
        assert_eq!(ledger.seal(2, 3), Err(Code::Aborted));
    }

    #[test]
    fn host_is_told_once_per_boundary() {
        let mut ledger = armed();
        assert!(ledger.packet(1));
        assert!(!ledger.packet(2));
        ledger.seal(1, 1).unwrap();
        assert!(ledger.packet(3));
        // Повтор Seal границу не двигает, и сообщать заново не о чем.
        ledger.seal(1, 1).unwrap();
        assert!(!ledger.packet(4));
    }

    #[test]
    fn packet_ids_wrap_around() {
        let mut ledger = with(&[u32::MAX - 1, u32::MAX, 0]);
        assert_eq!(ledger.seal(1, 1), Ok(3));
        ledger.packet(1);
        assert_eq!(ledger.release(1, 1), Ok(up(0, 3)));
        assert_eq!(ledger.seal(1, 2), Ok(1));
        assert_eq!(ledger.release(1, 2), Ok(up(1, 1)));
    }

    #[test]
    fn promote_releases_only_the_sealed_and_repeats_as_success() {
        let mut ledger = with(&[1, 2]);
        ledger.seal(1, 7).unwrap();
        ledger.packet(3);
        assert_eq!(ledger.promote(2, 7), Ok(up(2, 2)));
        assert_eq!(ledger.promote(2, 7), Ok(NOTHING));
        let status = ledger.status();
        assert_eq!((status.term, status.released), (2, 7));
        assert_eq!(held(&ledger), (1, 1));
        assert_eq!(ledger.seal(1, 8), Err(Code::Aborted));
    }

    #[test]
    fn promote_releases_all_accumulated_epochs() {
        let mut ledger = armed();
        // Пустую эпоху контроллер закрывает без Capture и Release (ADR-0013): она остаётся в учёте.
        assert_eq!(ledger.seal(1, 1), Ok(0));
        ledger.packet(1);
        ledger.seal(1, 2).unwrap();
        assert_eq!(ledger.promote(2, 2), Ok(up(1, 1)));
    }

    #[test]
    fn promote_of_another_epoch_releases_nothing_but_keeps_the_term() {
        let mut ledger = with(&[1]);
        ledger.seal(1, 2).unwrap();
        assert_eq!(ledger.promote(2, 1), Err(Code::FailedPrecondition));
        assert_eq!(ledger.promote(2, 3), Err(Code::FailedPrecondition));
        assert_eq!(held(&ledger), (1, 0));
        assert_eq!(ledger.release(1, 2), Err(Code::Aborted));
    }

    #[test]
    fn start_and_restart_hold_everything() {
        let mut ledger = with(&[1, 2]);
        assert_eq!(held(&ledger), (2, 2));
        ledger.seal(1, 1).unwrap();
        // Перезапуск: новый учёт не помнит эпох и ничего не выпускает.
        ledger = with(&[1]);
        assert_eq!(ledger.release(1, 1), Err(Code::FailedPrecondition));
        assert_eq!(ledger.promote(1, 1), Err(Code::FailedPrecondition));
        assert_eq!(held(&ledger), (1, 1));
    }

    #[test]
    fn hook_holds_everything() {
        let mut ledger = with(&[1]);
        ledger.seal(1, 1).unwrap();
        assert!(!ledger.hook());
        ledger.packet(2);
        assert!(ledger.hook());
        assert_eq!(held(&ledger), (2, 1));
        assert_eq!(ledger.status().released, 0);
        assert_eq!(ledger.promote(2, 1), Ok(up(1, 1)));
    }

    #[test]
    fn without_queue_or_rule_calls_are_unavailable() {
        let mut ledger = Ledger::new();
        assert!(!ledger.status().fault.is_empty());
        assert_eq!(ledger.seal(1, 1), Err(Code::Unavailable));
        ledger.armed();
        ledger.packet(1);
        ledger.seal(1, 1).unwrap();
        ledger.fail("правило снято");
        assert_eq!(ledger.seal(1, 1), Err(Code::Unavailable));
        assert_eq!(ledger.release(1, 1), Err(Code::Unavailable));
        assert_eq!(ledger.promote(1, 1), Err(Code::Unavailable));
        assert_eq!(ledger.status().fault, "правило снято");
        assert_eq!(held(&ledger), (0, 0));
    }
}

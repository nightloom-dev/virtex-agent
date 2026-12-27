//! Тревоги одной защиты: у каждой причины своя, в журнале и `Unit.alarm` — текст всех поднятых.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use contracts::lazarus::Alarm;
use contracts::lazarus::event::What;
use tokio::time::Instant;
use tonic::{Code, Status};

use crate::fleet::lock;
use crate::journal::Journal;

/// Причина тревоги; порядок — порядок текстов.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Cause {
    /// Новую машину теряем раз за разом, или защита в `FAILED`: брошена или не начата.
    Attempts,
    /// Оба воркера мертвы: ждём резервный.
    Workers,
    /// Резервный воркер там же, где машина, или мёртв.
    Standby,
    /// Воркеру машины мало места в пуле (A-37).
    Pool,
    /// Стоянки нет или порты на неё не переведены.
    Parking,
    /// Шаг failover не выходит, в том числе новая машина не запускается.
    Failover,
    /// Старую машину virtax не удаляет, карты у неё уже сняты (ADR-0022).
    Detached,
    /// Точка не становится готовой.
    Capture,
    /// Окно поколения стало полной компактификацией, или в окне без точек потеряли машину.
    Full,
    /// У агента есть вывод, а `Dirty` о нём не было (ADR-0019).
    Door,
    /// Вызовы агента долго не проходят (A-46).
    Agent,
}

/// Вызов остался без ответа агента. Прочий отказ — его ответ.
pub(crate) fn unanswered(refusal: &Status) -> bool {
    matches!(refusal.code(), Code::Unavailable | Code::NotFound | Code::DeadlineExceeded)
}

/// Сколько хост подряд отвечает, что машины на его воркере нет (ADR-0022). Запасным путём `NOT_FOUND` — машины нет и в
/// кластере: это разберёт первый шаг failover.
#[derive(Default)]
pub(crate) struct Absence {
    since: Option<Instant>,
    lasted: Duration,
}

impl Absence {
    /// Чем кончился вызов агента, начатый в `began`. Всё, кроме `NOT_FOUND`, и молчание тоже, счёт обрывает.
    pub(crate) fn heard(&mut self, began: Instant, refusal: Option<&Status>) {
        let absent = refusal.is_some_and(|refusal| refusal.code() == Code::NotFound);
        self.since = absent.then(|| self.since.unwrap_or(began));
        self.lasted = self.since.map_or(Duration::ZERO, |since| since.elapsed());
    }

    /// Прошёл ли срок: тогда машина потеряна, и это — почему.
    pub(crate) fn lost(&self, worker: &str, limit: Duration) -> Option<String> {
        let text = || format!("no machine on {worker}: its host has been saying so for {} s", self.lasted.as_secs());
        (self.since.is_some() && self.lasted >= limit).then(text)
    }
}

/// Молчание агента: отсчёт общий для всех вызовов.
struct Silence {
    /// Начало первого вызова без ответа после последнего ответа.
    since: Option<Instant>,
    /// Начало последнего вызова.
    last: Instant,
    absence: Absence,
    /// Вызовы, начатые раньше, были о машине, тревоги которой сняты.
    cleared: Instant,
}

impl Silence {
    fn new() -> Self {
        let now = Instant::now();
        Self { since: None, last: now, absence: Absence::default(), cleared: now }
    }
}

#[derive(Clone)]
pub(crate) struct Alarms {
    journal: Arc<Journal>,
    unit: String,
    raised: Arc<Mutex<BTreeMap<Cause, String>>>,
    silence: Arc<Mutex<Silence>>,
}

impl Alarms {
    pub(crate) fn new(journal: Arc<Journal>, unit: String) -> Self {
        Self { journal, unit, raised: Arc::default(), silence: Arc::new(Mutex::new(Silence::new())) }
    }

    /// Чем кончился вызов агента, начатый в `began`: без ответа `limit` подряд — тревога, один раз; первый ответ её
    /// снимает.
    pub(crate) fn heard(&self, began: Instant, refusal: Option<&Status>, limit: Duration) {
        let mut silence = lock(&self.silence);
        if began < silence.cleared {
            return;
        }
        silence.last = began;
        silence.absence.heard(began, refusal);
        let Some(refusal) = refusal.filter(|refusal| unanswered(refusal)) else {
            silence.since = None;
            return self.set(Cause::Agent, None);
        };
        let quiet = silence.since.get_or_insert(began).elapsed();
        let told = lock(&self.raised).contains_key(&Cause::Agent);
        if quiet >= limit && !told {
            let text = format!("the agent has not answered for {} s: {}", quiet.as_secs(), refusal.message());
            self.set(Cause::Agent, Some(text));
        }
    }

    /// Агент не ответил, и с последнего вызова прошло `pause`: пора спросить ещё, чем бы защита ни была занята.
    pub(crate) fn unheard(&self, pause: Duration) -> bool {
        let silence = lock(&self.silence);
        silence.since.is_some() && silence.last.elapsed() >= pause
    }

    /// Почему машина потеряна, если хост `limit` подряд отвечает, что на `worker` её нет.
    pub(crate) fn absent(&self, worker: &str, limit: Duration) -> Option<String> {
        lock(&self.silence).absence.lost(worker, limit)
    }

    /// Поднимает тревогу этой причины с таким текстом или снимает её; без перемен в журнал ничего не идёт.
    pub(crate) fn set(&self, cause: Cause, text: Option<String>) {
        self.change(|raised| match text {
            Some(text) => drop(raised.insert(cause, text)),
            None => drop(raised.remove(&cause)),
        });
    }

    /// Снимает все, что были о машине, которой больше нет. Счёт потерянных машин — о защите, а отделённые ещё не удалены:
    /// эти тревоги остаются.
    pub(crate) fn clear(&self) {
        let mut silence = lock(&self.silence);
        *silence = Silence::new();
        self.change(|raised| raised.retain(|cause, _| matches!(cause, Cause::Attempts | Cause::Detached)));
    }

    /// Защита в `FAILED`: из тревог остаётся одна эта.
    pub(crate) fn last(&self, text: String) {
        self.change(|raised| *raised = BTreeMap::from([(Cause::Attempts, text)]));
    }

    fn change(&self, change: impl FnOnce(&mut BTreeMap<Cause, String>)) {
        let mut raised = lock(&self.raised);
        let text = |raised: &BTreeMap<Cause, String>| raised.values().cloned().collect::<Vec<_>>().join("; ");
        let before = text(&raised);
        change(&mut raised);
        let after = text(&raised);
        if before == after {
            return;
        }
        // Под замком: записи двух причин не должны обогнать друг друга.
        let up = !after.is_empty();
        let text = if up { after } else { before };
        self.journal.record(&self.unit, What::Alarm(Alarm { text, raised: up }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn machine_is_lost_only_when_every_answer_of_the_term_was_not_found() {
        let mut absence = Absence::default();
        let (limit, not_found) = (Duration::from_secs(10), Status::not_found("нет такой машины"));
        let mut asked = async |refusal: Option<&Status>, wait: u64| {
            let began = Instant::now();
            tokio::time::advance(Duration::from_secs(wait)).await;
            absence.heard(began, refusal);
            absence.lost("w", limit)
        };
        // Молчание, отказ самого агента и ответ одинаково обрывают счёт.
        let (silent, refused) = (Status::unavailable("нет связи"), Status::failed_precondition("не тот boot_id"));
        for broken in [Some(&silent), Some(&refused), None] {
            assert_eq!(asked(Some(&not_found), 9).await, None);
            assert_eq!(asked(broken, 9).await, None);
        }
        assert_eq!(asked(Some(&not_found), 9).await, None);
        assert_eq!(
            asked(Some(&not_found), 1).await.as_deref(),
            Some("no machine on w: its host has been saying so for 10 s")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn silence_is_counted_from_the_last_answer_and_forgets_cleared_machines() {
        let journal = Arc::new(Journal::default());
        let alarms = Alarms::new(journal.clone(), "u".to_owned());
        let (limit, second) = (Duration::from_secs(10), Duration::from_secs(1));
        let lost = Status::deadline_exceeded("no answer");
        let texts = || lock(&alarms.raised).values().cloned().collect::<Vec<_>>();
        let fail = async |wait: u32| {
            let began = Instant::now();
            tokio::time::advance(second * wait).await;
            alarms.heard(began, Some(&lost), limit);
        };

        fail(9).await;
        assert!(texts().is_empty());
        fail(1).await;
        assert_eq!(texts(), ["the agent has not answered for 10 s: no answer"]);
        fail(5).await;
        assert_eq!(texts(), ["the agent has not answered for 10 s: no answer"]);
        assert_eq!(journal.read(0).len(), 1);
        alarms.heard(Instant::now(), None, limit);
        assert!(texts().is_empty());
        fail(9).await;
        assert!(texts().is_empty());

        // Вызов, начатый до снятия тревог, отсчёт новой машины не начинает.
        let stale = Instant::now();
        tokio::time::advance(second).await;
        alarms.clear();
        alarms.heard(stale, Some(&lost), limit);
        tokio::time::advance(limit).await;
        fail(1).await;
        assert!(texts().is_empty());
    }
}

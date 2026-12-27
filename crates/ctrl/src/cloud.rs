//! Действия контроллера над кластером (ADR-0007, ADR-0008) и их исполнение крейтом `virtax`. Каждое действие идемпотентно:
//! сначала читает, потом меняет; «уже сделано» — это успех. Метки и догадки о virtax — docs/modules/ctrl.md.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use contracts::GUEST_SERVICE;
use contracts::lazarus::WindowKind;
use tokio::sync::{Mutex, OwnedMutexGuard, mpsc};
use tonic::Status;
use virtax::{
    Client, Conflict, Disk, Error, Machine, Member, Missing, Point, PointState, PublicPort, Unavailable, UsesService,
};
use virtax_control_api::inside::{CallRequest, CallStart, Chunk, call_request};

use crate::events;
pub use crate::events::CloudEvent;
use crate::failover::{DECIDED, Failover, UNIT, detached};
use crate::fleet::lock;
use crate::link::Inside;

pub(crate) const TERM: &str = "lazarus.term";
pub(crate) const EPOCH: &str = "lazarus.epoch";
/// На точке — загрузка из ответа на `Seal`, на защищаемой машине — та, которую защищают.
pub(crate) const BOOT_ID: &str = "lazarus.boot_id";
/// Метка защищаемой машины: по ней новый запуск находит, что защищать и где поднимать.
pub(crate) const STANDBY: &str = "lazarus.standby";
/// Воркер защищаемой машины: у остановленной virtax его уже не называет.
pub(crate) const WORKER: &str = "lazarus.worker";
/// Вид открытого окна без гарантии: журнал умирает вместе с контроллером, а закрыть окно должен следующий.
pub(crate) const WINDOW: &str = "lazarus.window";
/// Последняя запечатанная эпоха при открытом окне: точек, по которым её узнал бы новый запуск, уже нет (ADR-0026).
const WINDOW_EPOCH: &str = "lazarus.window.epoch";
/// Машину потеряли, когда поднимать было не из чего: слова тревоги.
pub(crate) const FAILED: &str = "lazarus.failed";
/// До скольких байт режем значение метки: с запасом, virtax берёт 255 знаков (замер на 0.1.18 в эмуляции).
const LABEL: usize = 255;
/// Метка, которой человек кончает защиту машины (ADR-0021).
const PROTECT: (&str, &str) = ("lazarus.protect", "off");
/// Слова `Machine.waiting` о пределе слоёв памяти: ничего другого virtax об этой причине не говорит.
pub(crate) const LAYERS: &str = "layers, as many as a region may have";
/// События, которые получатель ещё не забрал; дальше поток ждёт его.
const QUEUED: usize = 64;

/// Поколение контроллера с метки машины; без неё — первое.
pub(crate) fn term(labels: &BTreeMap<String, String>) -> u64 {
    labels.get(TERM).and_then(|term| term.parse().ok()).unwrap_or(1)
}

/// Почему защита машины окончена, судя по её записи; `None` — не окончена. Решения о failover сильнее (ADR-0021).
pub(crate) fn unprotected(record: Option<&Machine>) -> Option<&'static str> {
    let Some(machine) = record else { return Some("записи о машине нет: удалил человек") };
    let (label, off) = PROTECT;
    machine.labels.get(label).is_some_and(|value| value == off).then_some("метка lazarus.protect=off")
}

/// Метка о самой машине: на точку, а с точки на другую машину она не переходит. Иначе машина, поднятая из точки человеком,
/// сошла бы за защищаемую.
pub(crate) fn own(label: &str) -> bool {
    [STANDBY, UNIT, WINDOW, WINDOW_EPOCH, FAILED, PROTECT.0].contains(&label) || label.starts_with(DECIDED)
}

/// Наших меток на машине под защитой нет: `vx machine update --label` заменяет все разом.
pub(crate) fn stripped(labels: &BTreeMap<String, String>) -> bool {
    [STANDBY, BOOT_ID].iter().any(|label| !labels.contains_key(*label))
}

/// Слова, которые поместятся в метку.
pub(crate) fn fitting(words: &str) -> &str {
    &words[..words.floor_char_boundary(LABEL)]
}

/// Окно, которое прошлый запуск открыл и не закрыл.
pub(crate) fn window(labels: &BTreeMap<String, String>) -> Option<WindowKind> {
    labels.get(WINDOW).and_then(|kind| WindowKind::from_str_name(kind))
}

/// Последняя запечатанная эпоха, которую помнит метка окна; окна нет — 0.
pub(crate) fn window_epoch(labels: &BTreeMap<String, String>) -> u64 {
    labels.get(WINDOW_EPOCH).and_then(|epoch| epoch.parse().ok()).unwrap_or_default()
}

fn window_labels((kind, epoch): (WindowKind, u64)) -> [(String, String); 2] {
    [(WINDOW, kind.as_str_name().to_owned()), (WINDOW_EPOCH, epoch.to_string())].map(|(key, value)| (key.into(), value))
}

/// Почему действие не вышло.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Пройдёт само или после чужого действия: повторить то же самое.
    Retry(String),
    /// Повтор ничего не изменит.
    Refused(String),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        let retry = match &error {
            Error::Unavailable(why) => !matches!(
                why,
                Unavailable::NotInApi | Unavailable::NotBuilt { .. } | Unavailable::RulesNotAgreed { .. }
            ),
            // Место в пуле освобождается; машина между фазами дойдёт, диск допишется, другой воркер его отпустит.
            Error::Transport(_) | Error::Exhausted(_) => true,
            Error::Conflict(
                Conflict::NotReady { .. }
                | Conflict::DiskNotLetGo { .. }
                | Conflict::WrongPhase { toward: Some(_), .. },
            ) => true,
            _ => false,
        };
        if retry { Self::Retry(error.to_string()) } else { Self::Refused(error.to_string()) }
    }
}

/// Метки точки: какая это эпоха и какой загрузки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub term: u64,
    pub epoch: u64,
    pub boot_id: String,
}

impl Mark {
    /// `None` — точка не наша или метки испорчены.
    pub fn read(labels: &BTreeMap<String, String>) -> Option<Self> {
        let number = |key| labels.get(key)?.parse().ok();
        Some(Self { term: number(TERM)?, epoch: number(EPOCH)?, boot_id: labels.get(BOOT_ID)?.clone() })
    }

    fn labels(&self) -> [(&'static str, String); 3] {
        [(TERM, self.term.to_string()), (EPOCH, self.epoch.to_string()), (BOOT_ID, self.boot_id.clone())]
    }
}

/// Воркер из `Cluster/Nodes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub at: String,
    pub alive: bool,
}

/// Место в пуле, в байтах; все тома вместе.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pool {
    pub size: u64,
    /// Роздано воркерам впрок, занято оно или нет.
    pub handed: u64,
    /// Свободного осталось столько — запись на диски стоит.
    pub reserve: u64,
    pub shares: Vec<Share>,
}

/// Сколько одного тома роздано воркеру и сколько из этого занято.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    pub worker: String,
    pub handed: u64,
    pub used: u64,
}

impl Pool {
    /// Сколько доступно воркеру сверх запаса: остаток розданного ему и не розданное никому. Тот же счёт — `pool_has` в
    /// `deploy/run/machine.sh`.
    pub fn room(&self, worker: &str) -> u64 {
        let own = self.shares.iter().filter(|share| share.worker == worker);
        let left: u64 = own.map(|share| share.handed.saturating_sub(share.used)).sum();
        (left + self.size.saturating_sub(self.handed)).saturating_sub(self.reserve)
    }
}

/// Всё, по чему новый запуск узнаёт защиты прошлого.
pub struct Everything {
    pub points: Vec<Point>,
    pub machines: Vec<Machine>,
    pub disks: Vec<Disk>,
    pub ports: Vec<PublicPort>,
}

/// Всё, что контроллер просит у кластера. [`Inside`] — запасной путь до агента.
#[tonic::async_trait]
pub trait Cloud: Inside {
    /// `None` — такой машины нет.
    async fn machine(&self, machine: &str) -> Result<Option<Machine>, Failure>;
    /// Свой блок адресов сети; `None` — сеть без него, адреса раздаёт кластер.
    async fn range(&self, network: &str) -> Result<Option<String>, Failure>;
    async fn points(&self, machine: &str) -> Result<Vec<Point>, Failure>;
    /// Точка с этими метками: уже снятая и не проваленная или новая. Ответ не значит, что она готова.
    async fn capture(&self, machine: &str, mark: &Mark) -> Result<Point, Failure>;
    /// Точки уже нет — успех.
    async fn remove_point(&self, point: &str) -> Result<(), Failure>;
    /// Даёт машине guest-сервис `lazarus-guest`, остальные её сервисы остаются.
    async fn add_guest(&self, machine: &str) -> Result<(), Failure>;
    async fn everything(&self) -> Result<Everything, Failure>;
    /// Помечает машину защищаемой с этим резервным воркером, остальные метки остаются. `begun` — защита начата заново:
    /// её загрузка и поколение, а прошлый `FAILED` снят.
    async fn set_standby(&self, machine: &str, standby: &str, begun: Option<(&str, u64)>) -> Result<(), Failure>;
    /// Возвращает стёртые метки защиты; имеющиеся не меняет. `window` — открытое окно, как в [`Cloud::set_window`]: его
    /// спрашивают в миг записи, раньше оно могло быть другим. `false` — нечего или нельзя: метки на месте, машины нет, она
    /// отделена или на ней `lazarus.protect=off`.
    async fn restore_marks(
        &self,
        machine: &str,
        marks: &[(&str, String)],
        window: &(dyn Fn() -> Option<(WindowKind, u64)> + Sync),
    ) -> Result<bool, Failure>;
    /// Помечает машину потерянной без возврата; машины уже нет — успех.
    async fn set_failed(&self, machine: &str, words: &str) -> Result<(), Failure>;
    /// Помечает машину открытым окном: его вид и последняя запечатанная эпоха. `None` — окна нет.
    async fn set_window(&self, machine: &str, window: Option<(WindowKind, u64)>) -> Result<(), Failure>;
    async fn nodes(&self) -> Result<Vec<Node>, Failure>;
    async fn pool(&self) -> Result<Pool, Failure>;
    /// Поток событий кластера; живёт, пока жив получатель, и сам переживает обрывы.
    fn events(&self) -> mpsc::Receiver<CloudEvent>;
    /// Действия failover над тем же кластером.
    fn failover(&self) -> &dyn Failover;
}

/// [`Cloud`] на Control API.
#[derive(Clone)]
pub struct Virtax {
    pub(crate) client: Client,
    /// Стоянку заводит кто-то один (`failover`).
    pub(crate) parking: Arc<Mutex<()>>,
    /// Метки машины или точки правит кто-то один: они заменяются целиком, и чужая правка между чтением и записью
    /// пропала бы. По id.
    labels: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl Virtax {
    pub fn new(client: Client) -> Self {
        Self { client, parking: Arc::default(), labels: Arc::default() }
    }

    async fn existing(&self, id: &str) -> Result<Machine, Failure> {
        self.machine(id).await?.ok_or_else(|| Failure::Refused(format!("машины {id} нет")))
    }

    /// Очередь править метки этой машины или точки.
    pub(crate) async fn turn(&self, id: &str) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = lock(&self.labels);
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
            turns.entry(id.to_owned()).or_default().clone()
        };
        turn.lock_owned().await
    }

    /// Правит метки машины; `false` — машины нет.
    pub(crate) async fn relabel(
        &self,
        machine: &str,
        change: impl FnOnce(&Machine, &mut BTreeMap<String, String>) + Send,
    ) -> Result<bool, Failure> {
        let _turn = self.turn(machine).await;
        let Some(now) = self.machine(machine).await? else { return Ok(false) };
        let mut labels = now.labels.clone();
        change(&now, &mut labels);
        if labels != now.labels {
            self.client.machine(&now.id).update().labels(labels).await?;
        }
        Ok(true)
    }
}

/// «Нет такой вещи» — не отказ, а ответ.
pub(crate) fn found<T>(answer: Result<T, Error>) -> Result<Option<T>, Failure> {
    match answer {
        Ok(thing) => Ok(Some(thing)),
        Err(Error::Missing(
            Missing::NoSuchMachine { .. } | Missing::NoSuchPoint { .. } | Missing::NoSuchDisk { .. },
        )) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[tonic::async_trait]
impl Cloud for Virtax {
    async fn machine(&self, machine: &str) -> Result<Option<Machine>, Failure> {
        found(self.client.machines().get(machine).await)
    }

    async fn range(&self, network: &str) -> Result<Option<String>, Failure> {
        Ok(self.client.network(network).get().await?.range)
    }

    async fn points(&self, machine: &str) -> Result<Vec<Point>, Failure> {
        Ok(self.client.points().list().of(machine).await?)
    }

    async fn capture(&self, machine: &str, mark: &Mark) -> Result<Point, Failure> {
        let mut taken = self.points(machine).await?;
        taken.retain(|p| Mark::read(&p.labels).as_ref() == Some(mark) && !matches!(p.state, PointState::Failed { .. }));
        // Из нескольких — готовая.
        taken.sort_by_key(|p| p.state != PointState::Ready);
        if let Some(point) = taken.into_iter().next() {
            return Ok(point);
        }
        let now = self.existing(machine).await?;
        // Заданные метки заменяют унаследованные целиком, а с точки они переходят на поднятую из неё машину.
        let mut labels = now.labels;
        labels.retain(|key, _| !own(key));
        labels.extend(mark.labels().map(|(key, value)| (key.to_owned(), value)));
        let mut capture = self.client.machine(machine).capture();
        // Имя точки получит поднятая из неё машина (`failover`).
        if !now.name.is_empty() {
            capture = capture.name(now.name);
        }
        Ok(labels.into_iter().fold(capture, |capture, (key, value)| capture.label(key, value)).await?)
    }

    async fn remove_point(&self, point: &str) -> Result<(), Failure> {
        if found(self.client.point(point).get().await)?.is_some() {
            found(self.client.point(point).remove().await)?;
        }
        Ok(())
    }

    async fn add_guest(&self, machine: &str) -> Result<(), Failure> {
        let now = self.existing(machine).await?;
        let has = now.inside.is_some_and(|inside| inside.services.iter().any(|s| s.service == GUEST_SERVICE));
        if !has {
            self.client.machine(machine).add_service(UsesService::new(GUEST_SERVICE)).await?;
        }
        Ok(())
    }

    async fn everything(&self) -> Result<Everything, Failure> {
        // Точки раньше машин: точка без машины — значит, машины уже нет.
        let points = self.client.points().list().await?;
        let machines = self.client.machines().list().await?;
        let (disks, ports) = (self.client.disks().list().await?, self.client.ports().list().await?);
        Ok(Everything { points, machines, disks, ports })
    }

    async fn set_standby(&self, machine: &str, standby: &str, begun: Option<(&str, u64)>) -> Result<(), Failure> {
        let marked = self.relabel(machine, |now, labels| {
            labels.insert(STANDBY.to_owned(), standby.to_owned());
            labels.extend(now.on.as_ref().map(|on| (WORKER.to_owned(), on.to_string())));
            if let Some((boot_id, term)) = begun {
                labels.insert(BOOT_ID.to_owned(), boot_id.to_owned());
                labels.insert(TERM.to_owned(), term.to_string());
                labels.remove(FAILED);
            }
        });
        if marked.await? { Ok(()) } else { Err(Failure::Refused(format!("машины {machine} нет"))) }
    }

    async fn restore_marks(
        &self,
        machine: &str,
        marks: &[(&str, String)],
        window: &(dyn Fn() -> Option<(WindowKind, u64)> + Sync),
    ) -> Result<bool, Failure> {
        let mut written = false;
        let restored = |now: &Machine, labels: &mut BTreeMap<_, _>| {
            // Запись перечитана: `off` мог появиться после той, по которой решили возвращать.
            if unprotected(Some(now)).is_some() || detached(labels) || !stripped(labels) {
                return;
            }
            let marks = marks.iter().map(|(key, value)| ((*key).to_owned(), value.clone()));
            for (key, value) in marks.chain(window().into_iter().flat_map(window_labels)) {
                labels.entry(key).or_insert(value);
            }
            written = true;
        };
        self.relabel(machine, restored).await?;
        Ok(written)
    }

    async fn set_failed(&self, machine: &str, words: &str) -> Result<(), Failure> {
        let failed = |_: &Machine, labels: &mut BTreeMap<_, _>| {
            labels.insert(FAILED.to_owned(), fitting(words).to_owned());
        };
        self.relabel(machine, failed).await.map(drop)
    }

    async fn set_window(&self, machine: &str, window: Option<(WindowKind, u64)>) -> Result<(), Failure> {
        let change = |_: &Machine, labels: &mut BTreeMap<_, _>| {
            labels.retain(|key: &String, _| ![WINDOW, WINDOW_EPOCH].contains(&key.as_str()));
            labels.extend(window.into_iter().flat_map(window_labels));
        };
        self.relabel(machine, change).await.map(drop)
    }

    async fn nodes(&self) -> Result<Vec<Node>, Failure> {
        let nodes = self.client.nodes().await.map_err(Failure::from)?;
        let workers = nodes.members.into_iter().filter_map(|member| match member {
            Member::Worker(worker) => Some(Node {
                name: worker.name.to_string(),
                at: worker.at,
                alive: worker.health == virtax::Health::Alive,
            }),
            _ => None,
        });
        Ok(workers.collect())
    }

    async fn pool(&self) -> Result<Pool, Failure> {
        let seen = self.client.pool().await?;
        let mut pool = Pool { reserve: seen.reserve.get(), ..Pool::default() };
        for volume in seen.volumes {
            pool.size += volume.size.get();
            pool.handed += volume.handed.get();
            pool.shares.extend(volume.by.into_iter().map(|by| Share {
                worker: by.node.to_string(),
                handed: by.handed.get(),
                used: by.used.get(),
            }));
        }
        Ok(pool)
    }

    fn events(&self) -> mpsc::Receiver<CloudEvent> {
        let (tell, told) = mpsc::channel(QUEUED);
        tokio::spawn(events::follow(self.client.clone(), tell));
        told
    }

    fn failover(&self) -> &dyn Failover {
        self
    }
}

#[tonic::async_trait]
impl Inside for Virtax {
    /// Сырой клиент, а не SDK: тому нечем сохранить код отказа агента (`ABORTED` и `FAILED_PRECONDITION` у него одно).
    async fn call(&self, machine: &str, method: &str, request: Vec<u8>) -> Result<Vec<u8>, Status> {
        let start =
            CallStart { machine: machine.to_owned(), service: GUEST_SERVICE.to_owned(), method: method.to_owned() };
        let said = [call_request::Request::Start(start), call_request::Request::Chunk(Chunk { bytes: request })]
            .map(|request| CallRequest { request: Some(request) });
        let mut inside = self.client.services().inside.clone();
        let mut answer = inside.call(tokio_stream::iter(said)).await.map_err(relayed)?.into_inner();
        let mut bytes = Vec::new();
        while let Some(chunk) = answer.message().await.map_err(relayed)? {
            bytes.extend(chunk.bytes);
        }
        Ok(bytes)
    }
}

/// Отказ `Inside/Call` кодами, которых ждёт вызывающий агента. У своих отказов virtax есть подробности в статусе; без них
/// это ответ агента или обрыв, и код остаётся.
fn relayed(status: Status) -> Status {
    if status.details().is_empty() {
        return status;
    }
    match Error::from(status) {
        Error::Missing(Missing::NoSuchMachine { .. }) => Status::not_found("такой машины нет"),
        // Свой `FAILED_PRECONDITION` virtax нельзя отдать как отказ агента выпускать эпоху.
        other => Status::unavailable(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use prost::Message;
    use tonic::Code;

    use super::*;

    /// Два тома: у `a` роздано на обоих.
    #[test]
    fn room_is_what_is_left_of_the_workers_own_and_of_nobodys_above_the_reserve() {
        let share = |worker: &str, handed, used| Share { worker: worker.to_owned(), handed, used };
        let shares = vec![share("a", 30, 10), share("b", 20, 20), share("a", 5, 1)];
        let pool = Pool { size: 100, handed: 55, reserve: 10, shares };
        assert_eq!(["a", "b", "c"].map(|worker| pool.room(worker)), [59, 35, 35]);
        assert_eq!(Pool { reserve: 46, ..pool }.room("b"), 0);
    }

    #[test]
    fn agent_refusal_keeps_its_code() {
        for code in [Code::Aborted, Code::FailedPrecondition, Code::Unavailable] {
            assert_eq!(relayed(Status::new(code, "агент")).code(), code);
        }
    }

    /// `google.rpc.Status` с одной деталью — так virtax называет свои отказы.
    #[derive(Clone, PartialEq, Message)]
    struct Detailed {
        #[prost(message, repeated, tag = "3")]
        details: Vec<Any>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct Any {
        #[prost(string, tag = "1")]
        type_url: String,
        #[prost(bytes = "vec", tag = "2")]
        value: Vec<u8>,
    }

    fn own(code: Code, name: &str) -> Status {
        detailed(code, name, &[])
    }

    fn detailed(code: Code, name: &str, value: &[u8]) -> Status {
        let detail = Any { type_url: format!("type.googleapis.com/virtax.{name}"), value: value.to_vec() };
        Status::with_details(code, "virtax", Detailed { details: vec![detail] }.encode_to_vec().into())
    }

    #[test]
    fn virtax_refusal_is_not_taken_for_the_agents() {
        let phase = own(Code::FailedPrecondition, "machine.WrongPhase");
        assert_eq!(relayed(phase).code(), Code::Unavailable);
        assert_eq!(relayed(own(Code::NotFound, "machine.NoSuchMachine")).code(), Code::NotFound);
    }

    #[test]
    fn refusals_are_split_into_retry_and_refused() {
        let conflict = |name, value: &[u8]| detailed(Code::FailedPrecondition, name, value);
        let retry = [
            Status::unavailable("обрыв"),
            Status::resource_exhausted("нет места"),
            own(Code::Unavailable, "cluster.NoLeader"),
            own(Code::Unavailable, "cluster.OutcomeUnknown"),
            // NotReady { point: "p" }.
            conflict("machine.NotReady", &[0x12, 1, b'p']),
            conflict("machine.DiskNotLetGo", &[]),
            // WrongPhase { toward: Some(..) }.
            conflict("machine.WrongPhase", &[0x10, 1]),
        ];
        for status in retry {
            let failure = Failure::from(Error::from(status));
            assert!(matches!(failure, Failure::Retry(_)), "{failure:?}");
        }
        let refused = [
            conflict("machine.WrongPhase", &[]),
            conflict("machine.AddressTaken", &[]),
            own(Code::NotFound, "machine.NoSuchMachine"),
            Status::invalid_argument("плохой запрос"),
            Status::permission_denied("нельзя"),
            Status::unimplemented("нет вызова"),
            own(Code::Unavailable, "control.machine.NotBuilt"),
            own(Code::Unavailable, "control.machine.RulesNotAgreed"),
        ];
        for status in refused {
            let failure = Failure::from(Error::from(status));
            assert!(matches!(failure, Failure::Refused(_)), "{failure:?}");
        }
    }
}

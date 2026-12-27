//! Бинарь `lazarus` против тестового сервера `Operator` с настоящими TLS и проверкой токена.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use contracts::lazarus::event::What;
use contracts::lazarus::operator_server::{Operator, OperatorServer};
use contracts::lazarus::{
    Event, EventsRequest, ProtectAnswer, ProtectRequest, State, StateChanged, Unit, UnitsAnswer, UnitsRequest, Window,
    Worker,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status};

mod support;
use support::unit;

const TOKEN: &str = "operator-secret-0123";

#[derive(Default)]
struct Script {
    /// Вызовы, которые остаются без ответа: по счёту с нуля.
    mute: std::ops::Range<usize>,
    /// Соединение рвут, пока такой вызов висит.
    cut: Option<Arc<Notify>>,
    /// Отказ на `Protect`; без него — успех.
    refuse: Option<&'static str>,
    /// Ответы `Status` по порядку; последний повторяется.
    statuses: Mutex<VecDeque<Result<UnitsAnswer, Status>>>,
    events: Vec<Event>,
    asked: Mutex<Vec<String>>,
}

struct Fake(Arc<Script>);

impl Fake {
    async fn asked(&self, call: String) {
        let number = {
            let mut asked = self.0.asked.lock().unwrap();
            asked.push(call);
            asked.len() - 1
        };
        if self.0.mute.contains(&number) {
            self.0.cut.iter().for_each(|cut| cut.notify_one());
            std::future::pending::<()>().await;
        }
    }
}

fn check<T>(request: &Request<T>) -> Result<(), Status> {
    let given = request.metadata().get("authorization").and_then(|v| v.to_str().ok());
    match given == Some(&format!("Bearer {TOKEN}")) {
        true => Ok(()),
        false => Err(Status::unauthenticated("this service needs its token")),
    }
}

#[tonic::async_trait]
impl Operator for Fake {
    type EventsStream = tokio_stream::Iter<std::vec::IntoIter<Result<Event, Status>>>;

    async fn protect(&self, request: Request<ProtectRequest>) -> Result<Response<ProtectAnswer>, Status> {
        check(&request)?;
        let ProtectRequest { machine, standby } = request.into_inner();
        self.asked(format!("protect {machine} {standby}")).await;
        match self.0.refuse {
            Some(why) => Err(Status::failed_precondition(why)),
            None => Ok(Response::new(ProtectAnswer { unit: Some(unit(State::Arming)) })),
        }
    }

    async fn status(&self, request: Request<UnitsRequest>) -> Result<Response<UnitsAnswer>, Status> {
        check(&request)?;
        self.asked(format!("status {}", request.get_ref().unit)).await;
        let mut statuses = self.0.statuses.lock().unwrap();
        let next = if statuses.len() > 1 { statuses.pop_front() } else { statuses.front().cloned() };
        next.expect("Status в сценарии").map(Response::new)
    }

    async fn events(&self, request: Request<EventsRequest>) -> Result<Response<Self::EventsStream>, Status> {
        check(&request)?;
        let EventsRequest { after, follow, run } = request.into_inner();
        self.asked(format!("events {after} {follow} {run}")).await;
        let events: Vec<_> = self.0.events.iter().cloned().map(Ok).collect();
        Ok(Response::new(tokio_stream::iter(events)))
    }
}

struct Stand {
    script: Arc<Script>,
    address: String,
    ca: PathBuf,
}

impl Drop for Stand {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.ca);
    }
}

async fn stand(script: Script) -> Stand {
    static NUMBER: AtomicUsize = AtomicUsize::new(0);
    let made = rcgen::generate_simple_self_signed(vec![contracts::CTRL_NAME.to_string()]).unwrap();
    let name = format!("lazarus-cli-{}-{}.pem", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed));
    let ca = std::env::temp_dir().join(name);
    std::fs::write(&ca, made.cert.pem()).unwrap();
    let identity = Identity::from_pem(made.cert.pem(), made.signing_key.serialize_pem());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let script = Arc::new(script);
    // Пинги как у lazarus-ctrl: не ответившего за это время он отключает.
    let ping = Some(Duration::from_millis(500));
    let server = Server::builder()
        .http2_keepalive_interval(ping)
        .http2_keepalive_timeout(ping)
        .tls_config(ServerTlsConfig::new().identity(identity))
        .unwrap()
        .add_service(OperatorServer::new(Fake(script.clone())))
        .serve_with_incoming(TcpListenerStream::new(listener));
    tokio::spawn(server);
    Stand { script, address, ca }
}

impl Stand {
    fn command(&self, token: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lazarus"));
        command.args(args).env("LAZARUS_CTRL", &self.address).env("LAZARUS_CA", &self.ca).env("LAZARUS_TOKEN", token);
        command.kill_on_drop(true).stdin(Stdio::null());
        command
    }

    async fn run(&self, args: &[&str]) -> (bool, String, String) {
        said(self.command(TOKEN, args).output().await.unwrap())
    }

    fn asked(&self) -> Vec<String> {
        self.script.asked.lock().unwrap().clone()
    }
}

/// Вывод `lazarus` читают судьи (A-47). Подделка говорит только по-английски: кириллица здесь — от самой команды.
fn english(text: &str) {
    assert!(!text.chars().any(|c| ('\u{400}'..='\u{4ff}').contains(&c)), "{text}");
}

fn said(output: Output) -> (bool, String, String) {
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let (out, err) = (text(output.stdout), text(output.stderr));
    english(&out);
    english(&err);
    (output.status.success(), out, err)
}

fn answer(units: Vec<Unit>) -> Result<UnitsAnswer, Status> {
    Ok(UnitsAnswer { units, run: "r1".into(), now_us: 10_000_000, ..UnitsAnswer::default() })
}

fn turned(unit: &str, to: State, why: &str) -> Event {
    let change = StateChanged { from: 1, to: to.into(), why: why.into() };
    Event { unit: unit.into(), what: Some(What::State(change)), ..Event::default() }
}

fn states(states: &[State]) -> Script {
    let statuses = states.iter().map(|&state| answer(vec![unit(state)])).collect();
    Script { statuses: Mutex::new(statuses), ..Script::default() }
}

const PROTECT: [&str; 4] = ["protect", "mch_a", "--standby", "worker-2"];

#[tokio::test]
async fn protect_waits_until_the_unit_is_protected() {
    let stand = stand(states(&[State::Arming, State::Arming, State::Arming, State::Protected])).await;
    let (ok, out, err) = stand.run(&PROTECT).await;
    assert!(ok, "{err}");
    assert_eq!(out, "mch_a: PROTECTED, standby worker worker-2\n");
    assert_eq!(
        stand.asked(),
        ["status mch_a", "protect mch_a worker-2", "status mch_a", "status mch_a", "status mch_a"]
    );
    assert_eq!(stand.script.statuses.lock().unwrap().len(), 1, "ответили раньше PROTECTED");

    let (ok, out, _) = stand.run(&[&PROTECT[..], &["--json"]].concat()).await;
    assert!(ok && out.starts_with(r#"{"unit":{"unit":"mch_a","machine":"mch_a","name":"redis","state":"PROTECTED","#));
    assert_eq!(out.lines().count(), 1);
}

#[tokio::test]
async fn protect_prints_why_it_was_refused_or_failed() {
    let refused = stand(Script { refuse: Some("the machine is not oci"), ..states(&[State::Arming]) }).await;
    let (ok, out, err) = refused.run(&[&PROTECT[..], &["--timeout", "10"]].concat()).await;
    assert!(!ok && out.is_empty());
    assert_eq!(err, "lazarus: the controller refused (FailedPrecondition): the machine is not oci\n");

    let events = vec![
        turned("mch_a", State::Failed, "last time"),
        turned("mch_a", State::Failed, "no base point"),
        // Та же машина ушла дальше: причина — у перехода в FAILED, а не у последнего.
        turned("mch_a", State::Fencing, "a later transition"),
        turned("mch_b", State::Failed, "another machine"),
    ];
    let failed = stand(Script { events, ..states(&[State::Arming, State::Arming, State::Failed]) }).await;
    let (ok, _, err) = failed.run(&PROTECT).await;
    assert!(!ok);
    assert_eq!(err, "lazarus: protection failed: no base point\n");

    let silent = stand(states(&[State::Failed])).await;
    assert_eq!(silent.run(&PROTECT).await.2, "lazarus: protection failed: no reason given, see lazarus events\n");
}

#[tokio::test]
async fn protect_says_that_the_protection_was_removed() {
    let events = vec![turned("mch_a", State::Unspecified, "label lazarus.protect=off")];
    let statuses = Mutex::new(VecDeque::from([answer(vec![]), answer(vec![unit(State::Arming)]), answer(vec![])]));
    let gone = stand(Script { events, statuses, ..Script::default() }).await;
    let (ok, _, err) = gone.run(&[&PROTECT[..], &["--timeout", "3"]].concat()).await;
    assert_eq!((ok, err.as_str()), (false, "lazarus: protection was removed: label lazarus.protect=off\n"));
}

#[tokio::test]
async fn a_restarted_controller_that_has_not_read_the_labels_yet_removed_nothing() {
    let restarted = |units| Ok(UnitsAnswer { run: "r2".into(), ..answer(units).unwrap() });
    let statuses = VecDeque::from([
        answer(vec![]),
        answer(vec![unit(State::Arming)]),
        restarted(vec![]),
        restarted(vec![]),
        restarted(vec![unit(State::Protected)]),
    ]);
    let stand = stand(Script { statuses: Mutex::new(statuses), ..Script::default() }).await;
    let (ok, _, err) = stand.run(&PROTECT).await;
    assert!(ok, "{err}");

    // Пустой список запуска, в котором машины ещё не видели, тоже не снятие защиты; увидели и пропала — снятие.
    let statuses = VecDeque::from([
        answer(vec![]),
        answer(vec![unit(State::Arming)]),
        restarted(vec![]),
        restarted(vec![unit(State::Arming)]),
        restarted(vec![]),
    ]);
    let stand = self::stand(Script { statuses: Mutex::new(statuses), ..Script::default() }).await;
    let (ok, _, err) = stand.run(&[&PROTECT[..], &["--timeout", "5"]].concat()).await;
    assert_eq!((ok, err.as_str()), (false, "lazarus: protection was removed: no reason given, see lazarus events\n"));
    assert_eq!(stand.asked().iter().filter(|asked| asked.starts_with("status")).count(), 5);

    // Пустой список в самом первом ответе после Protect — тоже.
    let statuses = VecDeque::from([answer(vec![]), answer(vec![]), answer(vec![unit(State::Protected)])]);
    let stand = self::stand(Script { statuses: Mutex::new(statuses), ..Script::default() }).await;
    let (ok, _, err) = stand.run(&[&PROTECT[..], &["--timeout", "5"]].concat()).await;
    assert!(ok, "{err}");
}

#[tokio::test]
async fn protect_gives_up_after_the_timeout() {
    let stand = stand(states(&[State::Arming])).await;
    let (ok, _, err) = stand.run(&[&PROTECT[..], &["--timeout", "1"]].concat()).await;
    assert!(!ok);
    let why = "not PROTECTED within 1 s (state: ARMING); the controller carries on by itself\n";
    assert!(err.contains(why), "{err}");
}

#[tokio::test]
async fn protect_asks_again_after_a_lost_answer_or_connection() {
    for cut in [None, Some(Arc::new(Notify::new()))] {
        let script = states(&[State::Arming, State::Arming, State::Protected]);
        let mut stand = stand(Script { mute: 3..4, cut: cut.clone(), ..script }).await;
        if let Some(cut) = cut {
            stand.address = severable(stand.address.clone(), cut, 0).await;
        }
        let (ok, _, err) = stand.run(&PROTECT).await;
        assert!(ok, "{err}");
        assert_eq!(stand.asked().len(), 5, "{:?}", stand.asked());
    }
}

#[tokio::test]
async fn protect_stops_at_a_refusal_and_names_the_silence_when_the_time_is_up() {
    let arming = || answer(vec![unit(State::Arming)]);
    let statuses = VecDeque::from([arming(), Err(Status::unavailable("not ready"))]);
    let refused = stand(Script { statuses: Mutex::new(statuses), ..Script::default() }).await;
    let (ok, _, err) = refused.run(&PROTECT).await;
    assert_eq!((ok, err.as_str()), (false, "lazarus: the controller refused (Unavailable): not ready\n"));

    let silent = stand(Script { mute: 2..usize::MAX, ..states(&[State::Arming]) }).await;
    let (ok, _, err) = silent.run(&[&PROTECT[..], &["--timeout", "4"]].concat()).await;
    assert!(!ok);
    let why = "within 4 s (state: unknown; the controller is unreachable (DeadlineExceeded): no answer to Status)";
    assert!(err.contains(why), "{err}");
}

/// Ответ на `Protect` (вызов 1, после первого `Status`) теряется вместе с соединением; `down` — сколько потом не принимают.
async fn cut_on_protect(script: Script, down: usize) -> Stand {
    let cut = Arc::new(Notify::new());
    let mut stand = stand(Script { mute: 1..2, cut: Some(cut.clone()), ..script }).await;
    stand.address = severable(stand.address.clone(), cut, down).await;
    stand
}

#[tokio::test]
async fn protect_is_repeated_after_a_broken_connection_or_a_restart() {
    let restarted = Ok(UnitsAnswer { run: "r2".into(), ..answer(vec![unit(State::Protected)]).unwrap() });
    for (down, after) in [(0, answer(vec![unit(State::Protected)])), (3, restarted)] {
        let statuses = Mutex::new(VecDeque::from([answer(vec![]), after]));
        let stand = cut_on_protect(Script { statuses, ..Script::default() }, down).await;
        let (ok, out, err) = stand.run(&[&PROTECT[..], &["--timeout", "10"]].concat()).await;
        assert!(ok, "{err}");
        assert_eq!(out, "mch_a: PROTECTED, standby worker worker-2\n");
        let protect = "protect mch_a worker-2";
        assert_eq!(stand.asked(), ["status mch_a", protect, protect, "status mch_a"]);
    }
}

#[tokio::test]
async fn a_repeated_protect_stops_at_a_refusal() {
    let script = Script { refuse: Some("a failover is running"), ..states(&[State::Arming]) };
    let stand = cut_on_protect(script, 0).await;
    let (ok, _, err) = stand.run(&[&PROTECT[..], &["--timeout", "10"]].concat()).await;
    let refused = "lazarus: the controller refused (FailedPrecondition): a failover is running\n";
    assert_eq!((ok, err.as_str()), (false, refused));
    assert_eq!(stand.asked().len(), 3, "{:?}", stand.asked());
}

#[tokio::test]
async fn protect_names_the_lost_link_when_the_controller_does_not_come_back() {
    let stand = cut_on_protect(states(&[State::Arming]), usize::MAX).await;
    let (ok, _, err) = stand.run(&[&PROTECT[..], &["--timeout", "2"]].concat()).await;
    assert!(!ok);
    assert!(err.contains("within 2 s (state: unknown; the controller is unreachable ("), "{err}");
    assert!(err.ends_with("; whether the protection began is unknown, see lazarus status mch_a\n"), "{err}");
}

#[tokio::test]
async fn protect_does_not_wait_for_a_controller_that_never_answered() {
    let stand = stand(Script { mute: 0..usize::MAX, ..Script::default() }).await;
    let (ok, _, err) = stand.run(&[&PROTECT[..], &["--timeout", "10"]].concat()).await;
    let silent = "lazarus: the controller is unreachable (DeadlineExceeded): no answer to Status\n";
    assert_eq!((ok, err.as_str()), (false, silent));
    assert_eq!(stand.asked(), ["status mch_a"]);
}

#[tokio::test]
async fn events_without_an_answer_are_unreachable() {
    let stand = stand(Script { mute: 0..1, ..Script::default() }).await;
    let (ok, _, err) = stand.run(&["events"]).await;
    let silent = "lazarus: the controller is unreachable (DeadlineExceeded): no answer to Events\n";
    assert_eq!((ok, err.as_str()), (false, silent));
}

#[tokio::test]
async fn a_lost_machine_has_no_open_window() {
    let mut failed = unit(State::Failed);
    failed.window = Some(Window { kind: 2, reason: 1, since_us: 6_800_000 });
    failed.alarm = "the machine is lost".into();
    let stand =
        stand(Script { statuses: Mutex::new(VecDeque::from([answer(vec![failed])])), ..Script::default() }).await;
    let (ok, out, err) = stand.run(&["status"]).await;
    assert!(ok, "{err}");
    assert!(out.lines().nth(1).unwrap().ends_with("worker-2  -"), "{out}");
    assert!(!out.contains("!! WINDOW") && out.contains("!! ALARM mch_a: the machine is lost\n"), "{out}");
}

#[tokio::test]
async fn status_prints_the_reference_table_with_the_open_window() {
    let mut compacting = unit(State::Compacting);
    compacting.window = Some(Window { kind: 1, reason: 1, since_us: 6_800_000 });
    compacting.alarm = "standby\x1b[2J is the same".into();
    let mut quiet = unit(State::Protected);
    (quiet.unit, quiet.machine, quiet.name) = ("mch_b".into(), "mch_b".into(), "pg".into());
    let workers = vec![
        Worker { name: "worker-1".into(), alive: true, linked: true, silent_ms: 40 },
        Worker { name: "worker-2".into(), alive: false, linked: false, silent_ms: 1200 },
    ];
    let full = UnitsAnswer { workers, ..answer(vec![compacting, quiet]).unwrap() };
    let script = Script { statuses: Mutex::new(VecDeque::from([Ok(full)])), ..Script::default() };
    let stand = stand(script).await;
    let (ok, out, err) = stand.run(&["status"]).await;
    assert!(ok, "{err}");
    let reference = "\
MACHINE  NAME   STATE       TERM  EPOCH  CHAIN  WORKER    STANDBY   WINDOW
mch_a    redis  COMPACTING  2     40     7      worker-1  worker-2  GENERATION 3.2 s
mch_b    pg     PROTECTED   2     40     7      worker-1  worker-2  -

!! WINDOW mch_a: unprotected for 3.2 s — GENERATION (EPOCHS): a failure rolls back to the base point
!! ALARM mch_a: standby [2J is the same

WORKER    VIRTAX  HOST       SILENT
worker-1  alive   stream up  40 ms
worker-2  DEAD    NO STREAM  1200 ms
";
    assert_eq!(out, reference);

    let (ok, out, _) = stand.run(&["status", "--json"]).await;
    assert!(ok && out.ends_with("\"run\":\"r1\",\"now_us\":10000000}\n"), "{out}");
    assert_eq!(out.lines().count(), 1);
    assert!(stand.run(&["status", "mch_b"]).await.0);
    assert_eq!(stand.asked().last().unwrap(), "status mch_b");
}

#[tokio::test]
async fn status_of_an_unprotected_machine_names_it() {
    let stand = stand(Script { statuses: Mutex::new(VecDeque::from([answer(vec![])])), ..Script::default() }).await;
    let (ok, out, err) = stand.run(&["status", "mch_x"]).await;
    assert!(ok && out.starts_with("machine mch_x is not protected\n"), "{out}{err}");
    assert!(stand.run(&["status"]).await.1.starts_with("no protected machines\n"));
}

#[tokio::test]
async fn a_full_window_warns_about_memory() {
    let mut full = unit(State::Compacting);
    full.window = Some(Window { kind: 2, reason: 2, since_us: 9_000_000 });
    let stand = stand(Script { statuses: Mutex::new(VecDeque::from([answer(vec![full])])), ..Script::default() }).await;
    let out = stand.run(&["status"]).await.1;
    assert!(
        out.contains("!! WINDOW mch_a: unprotected for 1.0 s — FULL (IDLE): a failure loses the memory\n"),
        "{out}"
    );
}

#[tokio::test]
async fn watch_redraws_in_place_and_keeps_the_table_while_the_link_is_lost() {
    let statuses = VecDeque::from([
        answer(vec![unit(State::Protected)]),
        Err(Status::unavailable("restarting")),
        answer(vec![unit(State::Compacting)]),
        // Единственный отказ, после которого ждать нечего, — он и завершает прогон.
        Err(Status::unauthenticated("the token was changed")),
    ]);
    let stand = stand(Script { statuses: Mutex::new(statuses), ..Script::default() }).await;
    let (ok, out, err) = stand.run(&["status", "mch_a", "--watch"]).await;
    assert!(stand.asked().iter().all(|asked| asked == "status mch_a"), "{:?}", stand.asked());
    assert!(!ok && err.contains("rejected the token"), "{err}");
    let frames: Vec<&str> = out.split("\x1b[H").collect();
    assert_eq!((frames.len(), frames[0]), (4, "\x1b[2J"));
    assert!(frames[1].contains("PROTECTED") && !frames[1].contains("STALE TABLE"));
    let stale = "STALE TABLE: the controller refused (Unavailable): restarting";
    assert!(frames[2].contains("PROTECTED") && frames[2].contains(stale));
    assert!(frames[3].contains("COMPACTING") && !frames[3].contains("STALE TABLE"));
    assert!(frames[3].ends_with("\x1b[K\n\x1b[J"));
}

#[tokio::test]
async fn events_are_lines_of_json_from_the_asked_place() {
    let event = |at| Event { at, run: "r1".into(), ..Event::default() };
    let stand = stand(Script { events: vec![event(8), event(9)], ..states(&[State::Protected]) }).await;
    let (ok, out, err) = stand.run(&["events", "--after", "7"]).await;
    assert!(ok, "{err}");
    let line = |at| format!("{{\"at\":{at},\"time_us\":0,\"run\":\"r1\",\"unit\":\"\"}}\n");
    assert_eq!(out, line(8) + &line(9));

    let (ok, out, err) = stand.run(&["events", "--follow", "--run", "r0", "--after", "3"]).await;
    assert!(!ok && out.lines().count() == 2 && err.contains("the controller closed the event stream"), "{err}");
    // Без --run место относится к нынешнему запуску.
    assert_eq!(stand.asked(), ["status ", "events 7 false r1", "events 3 true r0"]);
}

#[tokio::test]
async fn events_reach_a_slow_reader_whole() {
    let events = vec![turned("mch_a", State::Arming, &"x".repeat(200)); 20_000];
    let stand = stand(Script { events, ..Script::default() }).await;
    let child = stand.command(TOKEN, &["events"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // Часы настоящие: пинги идут по сокету в другой процесс. Всё это время труба полна.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (ok, out, err) = said(child.wait_with_output().await.unwrap());
    assert!(ok, "строк {}: {err}", out.lines().count());
    assert_eq!(out.lines().count(), 20_000);
}

#[tokio::test]
async fn a_wrong_token_is_refused_and_no_token_is_printed() {
    let stand = stand(states(&[State::Protected])).await;
    for args in [&["status"][..], &["events"], &PROTECT] {
        let (ok, out, err) = said(stand.command("wrong-secret-9876", args).output().await.unwrap());
        assert!(!ok && out.is_empty() && err.contains("rejected the token"), "{err}");
        assert!(!err.contains("wrong-secret"), "{err}");
    }
    let (ok, out, _) = said(stand.command(TOKEN, &["status", "--help"]).output().await.unwrap());
    assert!(ok && !out.contains(TOKEN), "{out}");
    // Флаг перекрывает окружение.
    let (ok, _, err) = said(stand.command("stale", &["status", "--token", TOKEN]).output().await.unwrap());
    assert!(ok, "{err}");
}

#[tokio::test]
async fn an_unreachable_controller_is_an_error() {
    let mut stand = stand(Script::default()).await;
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    stand.address = free.to_string();
    let (ok, out, err) = stand.run(&["status"]).await;
    assert!(!ok && out.is_empty());
    assert!(err.starts_with("lazarus: no connection to the controller: "), "{err}");
    assert!(!err.contains(TOKEN));
}

/// Пропускает байты к `to`, пока не позовут `cut`; тогда закрывает оба соединения, ещё `down` новых закрывает сразу (так
/// выглядит перезапуск) и пропускает дальше.
async fn severable(to: String, cut: Arc<Notify>, down: usize) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let mut refused = 0;
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            if refused > 0 {
                refused -= 1;
                continue;
            }
            let mut server = tokio::net::TcpStream::connect(&to).await.unwrap();
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                () = cut.notified() => refused = down,
            }
        }
    });
    address
}

#[tokio::test]
async fn a_broken_connection_is_not_called_a_refusal() {
    let cut = Arc::new(Notify::new());
    let mut stand = stand(Script { mute: 0..1, cut: Some(cut.clone()), ..Script::default() }).await;
    stand.address = severable(stand.address.clone(), cut, 0).await;
    let (ok, _, err) = stand.run(&PROTECT).await;
    assert!(!ok);
    assert!(err.starts_with("lazarus: the controller is unreachable ("), "{err}");
}

#[tokio::test]
async fn a_controller_that_does_not_answer_is_unreachable() {
    let stand = stand(Script { mute: 0..1, ..Script::default() }).await;
    let (ok, _, err) = stand.run(&["status"]).await;
    assert!(!ok);
    assert_eq!(err, "lazarus: the controller is unreachable (DeadlineExceeded): no answer to Status\n");
}

#[tokio::test]
async fn an_answer_of_the_controller_is_a_refusal_whatever_its_code() {
    for (status, code) in [
        (Status::unavailable("the standby is not written"), "Unavailable"),
        (Status::unknown("the standby is not written"), "Unknown"),
        (Status::cancelled("the standby is not written"), "Cancelled"),
    ] {
        let statuses = Mutex::new(VecDeque::from([Err(status)]));
        let stand = stand(Script { statuses, ..Script::default() }).await;
        let (ok, _, err) = stand.run(&["status"]).await;
        assert!(!ok);
        assert_eq!(err, format!("lazarus: the controller refused ({code}): the standby is not written\n"));
    }
}

#[tokio::test]
async fn the_help_and_the_errors_of_the_command_line_are_english() {
    let stand = stand(Script::default()).await;
    for command in [&[][..], &["protect"], &["status"], &["dashboard"], &["events"]] {
        let (ok, out, _) = stand.run(&[command, &["--help"]].concat()).await;
        assert!(ok && out.contains("Usage:"), "{command:?}: {out}");
    }
    assert!(stand.run(&["help"]).await.1.contains("Usage:"));
    for args in [&[][..], &["nonsense"], &["protect"], &["status", "--watch", "--json"]] {
        assert!(!stand.run(args).await.0, "{args:?}");
    }
    let missing = [
        (&["--ctrl", ""][..], "lazarus: --ctrl or LAZARUS_CTRL is not set"),
        (&["--ca", ""], "lazarus: --ca or LAZARUS_CA is not set"),
        (&["--token", ""], "lazarus: --token or LAZARUS_TOKEN is not set"),
        (&["--ctrl", "https://ctrl:7600"], "lazarus: the controller address is host:port, without a scheme"),
        (&["--ctrl", "bad address"], "lazarus: controller address or CA file: "),
        (&["--ca", "/nonexistent"], "lazarus: CA file /nonexistent: "),
        (&["--token", "a\nb"], "lazarus: the token has characters that are not allowed"),
    ];
    for (flags, said) in missing {
        // Пустой путь clap не принимает ни флагом, ни из окружения: CA просто не задаём.
        let mut command = stand.command(TOKEN, &["status"]);
        match flags {
            ["--ca", ""] => command.env_remove("LAZARUS_CA"),
            _ => command.args(flags),
        };
        let (ok, _, err) = self::said(command.output().await.unwrap());
        assert!(!ok && err.starts_with(said), "{flags:?}: {err}");
    }
    let (ok, _, err) = stand.run(&["dashboard"]).await;
    assert_eq!((ok, err.as_str()), (false, "lazarus: dashboard draws only in a terminal\n"));
}

/// `lazarus dashboard АРГУМЕНТЫ` в псевдотерминале 120×36: дождаться на экране `until`, нажать `key`. Возвращает всё сказанное;
/// первая и последняя строки — режим терминала до и после.
async fn in_a_terminal(stand: &Stand, args: &str, until: &[&str], key: &[u8]) -> String {
    let binary = env!("CARGO_BIN_EXE_lazarus");
    let line = format!("stty -g; stty rows 36 cols 120; '{binary}' dashboard {args}; stty -g");
    let mut command = Command::new("script");
    command.args(["-qec", &line, "/dev/null"]).env("LAZARUS_CTRL", &stand.address).env("LAZARUS_CA", &stand.ca);
    command.env("LAZARUS_TOKEN", TOKEN).stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
    let mut child = command.spawn().expect("нужна программа script (util-linux)");
    let (mut keys, mut screen) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let mut said = Vec::new();
    let mut pressed = false;
    let seen = async {
        let mut chunk = [0; 4096];
        loop {
            let read = screen.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            said.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&said);
            if !pressed && until.iter().all(|word| text.contains(word)) {
                keys.write_all(key).await.unwrap();
                pressed = true;
            }
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(20), seen).await;
    let said = String::from_utf8_lossy(&said).into_owned();
    english(&said);
    assert!(ended.is_ok() && pressed, "экран не дождался {until:?} или клавиши: {said:?}");
    assert!(child.wait().await.unwrap().success(), "{said:?}");
    said
}

#[tokio::test]
async fn the_dashboard_leaves_the_terminal_as_it_was() {
    for key in [&b"q"[..], b"\x03", b"\x1b"] {
        let event = Event { at: 1, run: "r1".into(), unit: "mch_a".into(), ..Event::default() };
        let stand = stand(Script { events: vec![event], ..states(&[State::Protected]) }).await;
        let said = in_a_terminal(&stand, "", &["WORKERS", "redis"], key).await;
        let lines: Vec<&str> = said.lines().map(str::trim_end).filter(|line| !line.is_empty()).collect();
        assert!(lines[lines.len() - 1].ends_with(lines[0]), "{said:?}");
        let at = |code: &str| said.rfind(code).unwrap_or_else(|| panic!("нет {code:?} в {said:?}"));
        assert!(at("\x1b[?1049l") > at("\x1b[?1049h") && at("\x1b[?25h") > at("\x1b[?25l"));
    }
}

#[tokio::test]
async fn the_dashboard_shows_the_asked_machine_and_the_numbers_of_the_report() {
    let other =
        Unit { unit: "mch_b".into(), machine: "mch_b".into(), name: "postgres".into(), ..unit(State::Protected) };
    let statuses = VecDeque::from([answer(vec![other, unit(State::Protected)])]);
    let stand = stand(Script { statuses: Mutex::new(statuses), ..Script::default() }).await;
    let report = stand.ca.with_extension("json");
    std::fs::write(&report, r#"{"losses":{"outside":4242,"in_window":17}}"#).unwrap();
    let args = format!("mch_a --report '{}'", report.display());
    let said = in_a_terminal(&stand, &args, &["redis", "4242"], b"q").await;
    std::fs::remove_file(&report).unwrap();
    assert!(!said.contains("postgres"), "{said:?}");
}

#[tokio::test]
async fn the_dashboard_marks_a_lost_link_and_reads_on_from_the_same_place() {
    let event = Event { at: 7, run: "r1".into(), unit: "mch_a".into(), ..Event::default() };
    let statuses = VecDeque::from([answer(vec![unit(State::Protected)]), Err(Status::unavailable("restarting"))]);
    let stand = stand(Script { events: vec![event], statuses: Mutex::new(statuses), ..Script::default() }).await;
    // Отметка о связи появляется через секунду молчания, к этому времени поток переподключён не раз.
    in_a_terminal(&stand, "", &["connection"], b"q").await;
    let asked: Vec<String> = stand.asked().into_iter().filter(|asked| asked.starts_with("events")).collect();
    assert_eq!(asked[..2], ["events 0 true r1", "events 7 true r1"]);
}

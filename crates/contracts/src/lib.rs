//! Контракты между модулями: сообщения, клиенты и серверы gRPC из `docs/architecture/contracts/*.proto`. Модули зависят друг
//! от друга только через этот крейт (INV-6). Изменение = ADR + задачи владельцам затронутых модулей
//! (docs/architecture/contracts/README.md).

/// Пакет `lazarus.v1`: `Guard`, `Door`, `Link`, `Operator`.
pub mod lazarus {
    tonic::include_proto!("lazarus.v1");
}

/// Чужой пакет `virtax.init`: что init virtax зовёт у guest-сервиса.
pub mod virtax_init {
    tonic::include_proto!("virtax.init");
}

/// Где агент слушает `Guard` и `virtax.init.Guest` внутри машины. Имя сокета задаёт virtax по имени сервиса.
pub const GUEST_SOCKET: &str = "/run/virtax/services/lazarus-guest.sock";
/// Имя guest-сервиса в virtax.
pub const GUEST_SERVICE: &str = "lazarus-guest";
/// Имя host-сервиса в virtax.
pub const HOST_SERVICE: &str = "lazarus-host";
/// Порт `Door` на адресе из `--listen`: единственное, кроме `lo`, исключение из правила NFQUEUE (ADR-0013).
pub const DOOR_PORT: u16 = 7601;
/// Порт контроллера: `Link` для хостов и `Operator` для оператора (ADR-0007, ADR-0014).
pub const CTRL_PORT: u16 = 7600;
/// Имя в сертификате контроллера: клиенты проверяют его, а не адрес (ADR-0014).
pub const CTRL_NAME: &str = "lazarus-ctrl";
/// Номер очереди NFQUEUE в машине (ADR-0004).
pub const QUEUE: u16 = 0;

/// Полные пути вызовов `Guard`: так вызов назван в `CtrlSaid.method`, `Hosted.Call` и `Inside/Call`.
pub mod guard {
    pub const SEAL: &str = "/lazarus.v1.Guard/Seal";
    pub const RELEASE: &str = "/lazarus.v1.Guard/Release";
    pub const PROMOTE: &str = "/lazarus.v1.Guard/Promote";
    pub const STATUS: &str = "/lazarus.v1.Guard/Status";
}

/// Вопрос к агенту, который идёт байтами через хост или `Inside/Call`: путь и тип ответа, чтобы их нельзя было перепутать.
pub trait GuardCall: prost::Message {
    const METHOD: &'static str;
    type Answer: prost::Message + Default;
}

impl GuardCall for lazarus::SealRequest {
    const METHOD: &'static str = guard::SEAL;
    type Answer = lazarus::SealAnswer;
}
impl GuardCall for lazarus::ReleaseRequest {
    const METHOD: &'static str = guard::RELEASE;
    type Answer = lazarus::ReleaseAnswer;
}
impl GuardCall for lazarus::PromoteRequest {
    const METHOD: &'static str = guard::PROMOTE;
    type Answer = lazarus::PromoteAnswer;
}
impl GuardCall for lazarus::StatusRequest {
    const METHOD: &'static str = guard::STATUS;
    type Answer = lazarus::StatusAnswer;
}

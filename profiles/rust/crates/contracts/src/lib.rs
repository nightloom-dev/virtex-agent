//! Контракты между модулями: трейты и типы. Модули зависят друг от друга только через этот крейт.
//! Изменение = ADR + задачи владельцам затронутых модулей (docs/architecture/contracts/README.md).

pub type ModuleName = &'static str;

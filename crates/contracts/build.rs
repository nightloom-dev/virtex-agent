//! Код контрактов из `docs/architecture/contracts/*.proto` — правда там, здесь её копии нет (ADR-0012).

use std::path::{Path, PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Путь — при запуске, а не env!: с общим target cargo берёт скрипт, собранный в другой копии репозитория.
    let dir = Path::new(&std::env::var("CARGO_MANIFEST_DIR")?).join("../../docs/architecture/contracts");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "proto") {
            println!("cargo:rerun-if-changed={}", path.display());
            files.push(path);
        }
    }
    files.sort();
    let set = protox::compile(&files, [&dir])?;
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    // Описание всех сообщений и вызовов: по нему тест сверяет, что крейт знает каждое.
    std::fs::write(out.join("contracts.bin"), prost::Message::encode_to_vec(&set))?;
    let mut config = tonic_prost_build::Config::new();
    config.enable_type_names();
    tonic_prost_build::configure().compile_fds_with_config(set, config)?;
    Ok(())
}

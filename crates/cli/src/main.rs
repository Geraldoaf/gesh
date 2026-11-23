mod completion;
mod editor;
mod highlight;
mod pty;

use ble_engine::Engine;
use std::path::PathBuf;

const INIT_BASH: &str = include_str!("../../../shell/init.bash");

fn main() {
    let args: Vec<String> = std::env::args().collect();

    match args.get(1).map(|s| s.as_str()) {
        None => {
            let engine = match Engine::open_default() {
                Ok(e) => e,
                Err(err) => {
                    eprintln!("ble-rs: erro ao abrir banco de histórico: {err}");
                    std::process::exit(1);
                }
            };
            if let Err(err) = pty::run_pty_session(engine) {
                eprintln!("ble-rs: erro na sessão PTY: {err}");
                std::process::exit(1);
            }
        }
        Some("init") => {
            print!("{INIT_BASH}");
        }
        Some("import-bash") => {
            let hist_path = args.get(2).map(PathBuf::from).unwrap_or_else(|| {
                let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                PathBuf::from(home).join(".bash_history")
            });
            let mut engine = Engine::open_default().expect("falha ao abrir storage");
            match engine.import_bash_history(&hist_path) {
                Ok(n) => println!(
                    "Importados {n} comandos de {} ({} comandos únicos na árvore).",
                    hist_path.display(),
                    engine.global_command_count()
                ),
                Err(err) => {
                    eprintln!("Erro ao importar {}: {err}", hist_path.display());
                    std::process::exit(1);
                }
            }
        }
        Some("suggest") => {
            // Subcomando útil para debug/benchmark rápido via CLI:
            // ble-rs suggest "<prefix>" [pwd]
            let prefix = args.get(2).map(|s| s.as_str()).unwrap_or("");
            let pwd = args.get(3).cloned().unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "/".to_string())
            });
            let engine = Engine::open_default().expect("falha ao abrir storage");
            let res = engine.suggest(&pwd, prefix, 10);
            for (i, s) in res.iter().enumerate() {
                println!(
                    "{}. {}  (score={:.2}, count={}, src={:?})",
                    i + 1,
                    s.command,
                    s.score,
                    s.count,
                    s.source
                );
            }
        }
        Some("record") => {
            // ble-rs record <pwd> <exit_code> <cmd>
            if args.len() < 5 {
                eprintln!("Uso: ble-rs record <pwd> <exit_code> <cmd>");
                std::process::exit(1);
            }
            let pwd = &args[2];
            let exit_code: i32 = args[3].parse().unwrap_or(0);
            let cmd = &args[4];
            let mut engine = Engine::open_default().expect("falha ao abrir storage");
            engine.record(pwd, cmd, exit_code);
        }
        Some("compact") => {
            let mut engine = match Engine::open_default() {
                Ok(e) => e,
                Err(err) => {
                    eprintln!("ble-rs: erro ao abrir banco de histórico: {err}");
                    std::process::exit(1);
                }
            };
            match engine.compact() {
                Ok(()) => println!(
                    "Snapshot compactado com sucesso ({} comandos únicos na árvore).",
                    engine.global_command_count()
                ),
                Err(err) => {
                    eprintln!("ble-rs: erro ao compactar snapshot: {err}");
                    std::process::exit(1);
                }
            }
        }
        Some("--help" | "-h" | "help") => {
            println!(
                "ble-rs — Editor de linha + motor de sugestões em árvore para Bash\n\n\
                 USO:\n  \
                   ble-rs                           Inicia sessão Bash com sugestões em árvore\n  \
                   ble-rs import-bash [caminho]     Importa ~/.bash_history como seed inicial\n  \
                   ble-rs compact                   Compacta o histórico em snapshot binário\n  \
                   ble-rs suggest <prefixo> [pwd]   Testa sugestões para um prefixo e diretório\n  \
                   ble-rs init                      Imprime script de integração Bash (OSC 7/133)"
            );
        }
        Some(other) => {
            eprintln!("Subcomando desconhecido: {other}. Use `ble-rs --help`.");
            std::process::exit(1);
        }
    }
}

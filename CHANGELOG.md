# Changelog

Todas as mudanças notáveis deste projeto serão documentadas neste arquivo.

O formato é baseado no [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
e este projeto adere ao [SemVer](https://semver.org/).

## [Unreleased]

### Added
- Snapshot binário v4 com trailer CRC32 obrigatório, verificação de unicidade das tabelas de strings e preservação de `last_exit_code` nas transições de Markov.
- Edição multi-linha com `Ctrl+J` e `Shift+Enter`, navegação `Ctrl+B`/`Ctrl+F` e preservação do buffer em `Ctrl+L`.
- Guard de versão `Bash >= 4.4` e `trap` de restauração de eco em `shell/init.bash`.
- CI via GitHub Actions (Linux e macOS), `deny.toml` e metadados de publicação.
- Cache com TTL/limite no `StackIndex` e `BTreeMap` com range scan no `FuzzyIndex`.
- Busca interativa *smart-case* com cache lowercase seletivo apenas para comandos não-ASCII.

### Fixed
- `mask_value` agora mascara integralmente valores com menos de 12 caracteres (`< 12`).
- Sanitização de caracteres de controle no render, no paste e nas mensagens de erro de `.env`.
- `is_secret_name` unificado entre `scrub.rs` e `gesh env status`, incluindo flags CLI compostas, headers `-H` colados e prefixos modernos.
- `load_env_profile` valida diretório e UID contra symlinks/TOCTOU; `current_euid` e `O_NOFOLLOW` portáveis via `rustix` mantendo `#![forbid(unsafe_code)]`.
- `PROMPT_COMMAND` captura `$?` antes de hooks externos (array/string, sem `;;`); `_GESH_OSC_TOKEN` definido somente após `~/.bashrc`.
- Proteção contra vazamento de comandos `ignorespace` via `prev_cmd` e aplicação consistente de filtros em `reload_tail`.
- Normalização canônica de `pwd` resolvendo `..` em todos os índices.
- Consistência de WAL concorrente (`fstat` pós-append, `reload_tail` pré-append e confirmação de snapshot em background).

## [0.1.0] - 2026-11-24

### Added
- Editor de linha interativo sobre o Bash real via PTY: ghost text com contador `[1/N]`, busca interativa `Ctrl+R`, completion multi-segmento estilo Zsh, pager multi-coluna estilo Fish e syntax highlighting em tempo real.
- Motor de sugestões (`gesh-engine`): árvore de diretórios + `RadixTrie` por pasta, ranking frecency/Markov de 1ª ordem, índices fuzzy e de stack, validação de caminhos e scrubbing de segredos.
- Persistência segura: `events.jsonl` + `snapshot.bin` (`0700`/`0600`), compactação em segundo plano, `gesh gc`/`gesh forget` e importadores Bash/Zsh/Fish.
- Gerenciador de `$PATH` e perfis `.env`/segredos com denylist de variáveis perigosas.
- Integração Bash via `shell/init.bash` (OSC 7/133/1337).

[Unreleased]: https://github.com/Geraldoaf/gesh/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Geraldoaf/gesh/releases/tag/v0.1.0

# gesh

[![Rust](https://img.shields.io/badge/Rust-Edition%202021-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Safe Rust](https://img.shields.io/badge/unsafe-forbidden-brightgreen)](crates/engine/src/lib.rs)
[![Version](https://img.shields.io/badge/version-0.1.0-blue)](Cargo.toml)
[![Shell](https://img.shields.io/badge/shell-Bash-4EAA25?logo=gnubash&logoColor=white)](shell/init.bash)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

Editor de linha em Rust para o Bash.

## Sobre o projeto

O `gesh` não substitui o Bash — ele roda por cima do Bash real através de um PTY. Tudo o que já faz parte do seu ambiente continua funcionando normalmente: `~/.bashrc`, aliases, funções, prompts como Starship, gerenciadores como NVM, pipes, controle de jobs e programas em tela cheia (`vim`, `nvim`, `htop`, `less`, `sudo`).

A ideia é trazer para o Bash recursos do dia a dia inspirados no **Fish** e no **Zsh**, sem precisar migrar de shell nem reescrever scripts:

- **Inspirações no Fish:** sugestões inline enquanto você digita (*ghost text*), syntax highlighting em tempo real, menu de completion em colunas abaixo do prompt (pager), abreviações expansíveis, navegação de pastas da sessão (`Alt+←`/`Alt+→`, estilo `prevd`/`nextd`) e gerenciamento persistente do `$PATH` com `gesh_add_path` (`add_path`, inspirado no `fish_add_path`).
- **Inspirações no Zsh:** completion multi-segmento de caminhos (`cd d/p/g<Tab>` -> `cd Documentos/Projetos/gesh/`), busca *smart-case* (ignora maiúsculas quando tudo está em minúsculo), `auto_cd` e `suffix_aliases`.

### Como funciona o histórico

Em vez de guardar o histórico em uma única lista linear sem contexto, o `gesh` combina uma **árvore de diretórios** com **listas ordenadas por prioridade (MRU)**:

1. **Árvore de diretórios (`DirTree`):** espelha a hierarquia das pastas visitadas (`$PWD`), com acesso direto em `O(1)` ao nó do diretório atual e relação de parentesco com diretórios pai e irmãos.
2. **Lista de comandos por diretório (`HistoryList`):** cada pasta na `DirTree` (e o índice global) mantém uma lista contígua de IDs internados (`CommandInterner`) ordenada do comando mais recente para o mais antigo (como no Fish e no Zsh), junto com contagem de uso, data da última execução e código de saída.

Com isso, a busca durante a digitação percorre a lista da pasta atual (`strict_dir = true` por padrão), ranqueia por *frecency* (frequência + recência + código de saída) e combina o resultado com transições de Markov (qual comando costuma vir logo depois do anterior naquela pasta). Comandos de um projeto não aparecem por engano em outro, enquanto o histórico global continua acessível pelo `Ctrl+R`.

## Como compilar

Você precisa de **Rust** e **Cargo** instalados.

```bash
git clone https://github.com/Geraldoaf/gesh.git
cd gesh
cargo build --release --workspace
```

O binário fica em `target/release/gesh`.

Para deixar no `$PATH`:

```bash
mkdir -p ~/.local/bin
ln -sf "$PWD/target/release/gesh" ~/.local/bin/gesh
```

Opcionalmente, crie o arquivo de configuração padrão e importe seu histórico atual:

```bash
gesh config init
gesh import-bash
gesh import-zsh
gesh import-fish
```

Para iniciar uma sessão:

```bash
gesh
```

Se quiser iniciar o `gesh` automaticamente ao abrir um Bash interativo, adicione ao final do `~/.bashrc`:

```bash
if [[ $- == *i* && -z "${GESH_ACTIVE:-}" && -x "$HOME/.local/bin/gesh" ]]; then
  exec "$HOME/.local/bin/gesh"
fi
```

## Funcionalidades

- **Sugestões inline por diretório:** o histórico é separado por pasta (`$PWD`), priorizando comandos mais usados, mais recentes e sequências que costumam vir em seguida. Por padrão (`strict_dir = true`), o texto sugerido mostra apenas comandos da pasta atual; para buscar em todo o histórico, use `Ctrl+R`.
- **Fallback para comandos e caminhos:** quando ainda não há histórico na pasta, sugere comandos do `$PATH` e arquivos ou diretórios compatíveis com o comando digitado (ex.: `cd ` sugere pastas; `cat ` sugere arquivos).
- **Completion multi-segmento e menu (pager):** permite abreviar vários níveis de caminho (`cd d/p/g<Tab>` -> `cd Documentos/Projetos/gesh/`), ignora diferença entre maiúsculas e minúsculas quando digitado em minúsculo e abre um menu em colunas abaixo do prompt quando há várias opções.
- **Busca no histórico (`Ctrl+R`):** busca interativa abaixo do prompt com troca rápida entre `[Diretório]` e `[Global]`.
- **Syntax highlighting:** colore comandos válidos em verde, comandos não encontrados em vermelho, flags em ciano, strings em amarelo, operadores em magenta e caminhos existentes com sublinhado. Suporta múltiplas linhas e detecta aliases e funções carregados no Bash.
- **Abreviações, `auto_cd` e `suffix_aliases`:** expande abreviações ao teclar `Espaço` ou `Enter` (com `{}` para posicionar o cursor), entra direto em pastas ao digitar o caminho (`auto_cd = true`) e abre arquivos por extensão (`[suffix_aliases]`).
- **Gerenciamento de `$PATH` e `.env`:** inclui os comandos `gesh_add_path` (`add_path`) para salvar entradas do `$PATH` em `~/.config/gesh/paths.toml` e `gesh_env` (`load_env`) para carregar arquivos `.env` e gerenciar perfis salvos em `~/.local/share/gesh/envs/` (permissão `0600`).
- **Privacidade e limpeza do histórico:** evita salvar comandos com tokens, senhas e chaves (`scrub_secrets = true`), usa proteção contra colagem com quebras de linha (*bracketed paste*), grava dados em `0700`/`0600` e disponibiliza `gesh forget <padrão>` e `gesh gc` para remover entradas.

## Atalhos de tecla

### Sugestões e completion

| Atalho | Ação |
|---|---|
| `Tab` | Aceita a sugestão, completa caminho ou abre o menu |
| `Tab Tab` (≤ 500 ms) | Desfaz o 1º `Tab` e abre o menu com todas as opções |
| `Shift+Tab` | Abre o menu direto, ignorando o histórico |
| `→` / `End` / `Ctrl+E` | Aceita a sugestão inteira (com cursor no fim da linha) |
| `Ctrl+→` / `Alt+F` | Aceita só a próxima palavra da sugestão |
| `Alt+N` / `Alt+P` | Alterna entre as sugestões (`[1/N]`) |

### Histórico e navegação

| Atalho | Ação |
|---|---|
| `Ctrl+R` | Busca no histórico (`Ctrl+R` ou `Alt+D` alterna `[Diretório]` e `[Global]`) |
| `↑` / `↓` | Navega no histórico filtrado pelo prefixo digitado |
| `Alt+↑` / `Alt+↓` | Insere argumentos de comandos recentes na posição do cursor |
| `Alt+←` / `Alt+→` | Volta ou avança no histórico de diretórios da sessão |

### Edição de linha

| Atalho | Ação |
|---|---|
| `Ctrl+A` / `Home` | Vai para o início da linha |
| `Ctrl+E` / `End` | Vai para o fim da linha |
| `Ctrl+←` / `Alt+B` | Volta para o início da palavra anterior |
| `Ctrl+W` / `Alt+Backspace` | Apaga a palavra anterior |
| `Ctrl+U` / `Ctrl+K` | Apaga até o início / até o fim da linha |
| `Ctrl+D` | Apaga o caractere sob o cursor (ou fecha o shell se a linha estiver vazia) |
| `Ctrl+L` | Limpa a tela |
| `Ctrl+C` | Cancela a linha atual |

## Arquivo de configuração

O arquivo fica em `~/.config/gesh/config.toml` e pode ser criado com `gesh config init` (use `--force` para sobrescrever).

```toml
# Pesos de contexto
weight_exact_dir = 10.0
weight_nearby_dir = 2.0
weight_markov = 6.0
weight_stack = 4.0
weight_global = 1.0

# Penalidade quando o comando termina com exit_code != 0
error_penalty = 0.2

# Meia-vida de recência em segundos (padrão: 7 dias)
half_life_secs = 604800.0

# Valida destinos de `cd` e arquivos lidos relativos ao $PWD
validate_cd_paths = true

# Limite de sugestões e tamanho mínimo de comando gravado
max_suggestions = 10
min_command_len = 2

# Impede gravar comandos com tokens, senhas ou chaves
scrub_secrets = true

# Busca fuzzy por tokens quando o prefixo retorna poucos resultados
fuzzy_fallback = true

# Executa `cd` ao pressionar Enter em um caminho de diretório existente
auto_cd = false

# Mostra apenas histórico da pasta atual nas sugestões inline (Ctrl+R continua global)
strict_dir = true

# Abreviações expandidas com Espaço ou Enter (`{}` marca onde o cursor fica)
[abbreviations]
# gst = "git status"
# gc = "git commit -m '{}'"

# Comandos associados a extensões de arquivo ao pressionar Enter
[suffix_aliases]
# rs = "nvim"
# md = "bat"
```

## Roadmap

- [x] Motor de sugestões (`DirTree` + `HistoryList` MRU) com Markov, *frecency* e fallback *fuzzy*
- [x] Completion multi-segmento, menu em colunas (pager), busca `Ctrl+R` e syntax highlighting
- [x] Persistência em WAL + snapshot binário, `gesh forget`, `gesh gc` e filtro de segredos
- [x] Comandos `gesh_add_path` e `gesh_env` integrados à sessão
- [ ] CI com testes, `clippy` e builds automáticos
- [ ] Distribuição via GitHub Releases, `cargo install`, AUR e Homebrew
- [ ] Cores configuráveis no `config.toml` para syntax highlighting e pager
- [ ] Modo de edição Vi (*vi-mode*) opcional no prompt
- [ ] Completion específico por subcomando (ex.: `git`, `cargo`, `docker`)

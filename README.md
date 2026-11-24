# gesh

Editor de linha interativo e motor de sugestões inteligente em **Rust** para o Bash — projetado como alternativa de alta performance ao `ble.sh`.

---

## O que é o `gesh`?

**O `gesh` não é um shell novo.** Ele atua como um **addon / editor de linha (PTY wrapper) sobre o Bash real**, substituindo a interface de digitação do Readline/`ble.sh` enquanto mantém o seu Bash intacto executando os comandos por baixo.

Isso significa que tudo o que você já usa no Bash continua funcionando normalmente:
- Carregamento automático do `~/.bashrc` (filtrando apenas ativações antigas do `ble.sh` / `ble-attach` para evitar conflito)
- Prompts customizados (como **Starship**), gerenciadores de versão (como **NVM**), `aliases` e funções do shell
- Pipelines, redirecionamentos, subshells, controle de jobs (`fg`/`bg`), `Ctrl+C` e aplicativos em tela cheia (`vim`, `nvim`, `htop`, `less`, `sudo`)

---

## Instalação e Primeiros Passos

### Pré-requisitos
- **Rust / Cargo** para compilar o projeto

### 1. Compilar o projeto

```bash
cargo build --release --workspace
```

Isso gera o binário CLI/editor em `target/release/gesh`.

### 2. Instalar no `$PATH` (opcional)

```bash
mkdir -p ~/.local/bin
ln -sf "$PWD/target/release/gesh" ~/.local/bin/gesh
```

### 3. Gerar configuração e importar histórico (opcional)

```bash
# Cria ~/.config/gesh/config.toml comentado com os valores padrão
gesh config init

# Importa histórico existente como ponto de partida (escolha os que usar)
gesh import-bash
gesh import-zsh
gesh import-fish
```

### 4. Iniciar uma sessão

```bash
gesh
```

> **Dica (auto-início no `~/.bashrc`):** se quiser abrir o `gesh` automaticamente ao iniciar um Bash interativo, verifique a variável `GESH_ACTIVE` para evitar recursão infinita:
> ```bash
> if [[ $- == *i* && -z "${GESH_ACTIVE:-}" && -x "$HOME/.local/bin/gesh" ]]; then
>   exec "$HOME/.local/bin/gesh"
> fi
> ```

---

## Funcionalidades e Como Usar

### 1. Árvore de 2 Níveis por Diretório (`DirTree` + `RadixTrie`) e `strict_dir`

O motor organiza o histórico em uma estrutura de **2 níveis**:
1. Uma **árvore de diretórios (`$PWD`)** mantendo o contexto separado por pasta.
2. Dentro de cada diretório, uma **`RadixTrie` própria** com os comandos executados ali.

Por padrão (`strict_dir = true`), as sugestões inline exibem **apenas o histórico da pasta atual**, evitando que comandos de outros diretórios (como `cat /etc/fstab`) apareçam em um repositório novo. Se precisar buscar algo executado em qualquer lugar, o histórico global continua sempre acessível via **`Ctrl+R`**.

> Caso prefira sugestões globais/por stack também no ghost text inline, altere `strict_dir = false` no `~/.config/gesh/config.toml`.

O ranqueamento combina quatro sinais:
- **Frecency**: equilibra quantidade de usos com recência temporal (`half_life_secs`, padrão de 7 dias) e aplica penalidade (`error_penalty = 0.2`) a comandos que falharam (`exit_code != 0`).
- **Previsão por Markov (1ª ordem)**: aprende transições `comando_anterior -> próximo_comando` no diretório. Exemplo: se depois de `git add .` você costuma rodar `git commit -m "..."`, esse comando sobe para o topo na próxima sugestão.
- **Validação de caminhos (`validate_cd_paths = true`)**: ignora sugestões de `cd <pasta>` para diretórios que não existem mais e reduz a pontuação de comandos de leitura (`cat`, `bat`, `less`, `head`, `tail`, `ls`, `rm`, `source`) caso o arquivo não exista em `$PWD`.
- **Fallback fuzzy por tokens (`fuzzy_fallback = true`)**: quando a busca exata por prefixo retorna menos resultados que o limite, completa buscando por prefixo de tokens (ex.: digitar `cd ble` encontra `cd Documentos/Projetos/ble`).

---

### 2. Sugestões Inline (*Ghost Text*), Contador `[1/N]` e Fallbacks Locais

Conforme você digita, a melhor sugestão aparece em cinza após o cursor junto com o indicador `[1/N]` quando há múltiplas alternativas:
- **`Tab`**, **`→`**, **`End`** ou **`Ctrl+E`** (com cursor no fim da linha): aceitam a sugestão inteira.
- **`Ctrl+→`** ou **`Alt+F`**: aceita apenas a **próxima palavra/segmento** (útil para aproveitar o início de um comando longo e editar só os argumentos).
- **`Alt+N` / `Alt+P`**: ciclam entre as opções disponíveis em `[1/N]`.

Quando ainda não existe histórico correspondente na pasta atual, o editor aciona dois fallbacks inteligentes:
- **Comandos por stack + `$PATH`**: detecta marcadores no diretório atual (`Cargo.toml`, `go.mod`, `package.json`, `pyproject.toml`/`requirements.txt`, `Dockerfile`, `.git`) e prioriza comandos da stack (por exemplo, digitar `ca` dentro de um projeto Rust sugere `cargo`), seguidos de comandos comuns e executáveis/builtins/aliases conhecidos.
- **Caminhos conscientes do comando**:
  - `cat ` (ou `bat `, `less `, `more `, `head `, `tail `, `source `, `. `, `wc `, `jq `) sugere **apenas arquivos reais** da pasta com `[1/N]`.
  - `cd ` (ou `pushd `, `rmdir `) sugere **apenas diretórios**.
  - Editores e manipuladores (`nvim`, `vim`, `vi`, `nano`, `code`, `micro`, `hx`, `emacs`, `rm`, `cp`, `mv`, `chmod`, `chown`) priorizam arquivos antes de pastas.

---

### 3. Completion Estilo Zsh e Menu Interativo (Pager) Estilo Fish

- **Completion multi-segmento**: abrevie múltiplos níveis de caminho em uma tacada só:
  ```bash
  cd d/p/b<Tab>   # expande para: cd Documentos/Projetos/ble/
  ```
- **Smart-case**: digitar tudo em minúsculas ignora diferença entre maiúsculas e minúsculas (`cat r` completa `cat README.md`); basta incluir uma letra maiúscula para exigir correspondência exata.
- **Menu multi-coluna abaixo do prompt (Pager)**:
  - Apertar **`Tab`** quando há múltiplos caminhos ou comandos compatíveis (sem sugestão única no histórico) abre o menu visual abaixo do prompt.
  - **`Tab Tab` rápido (≤ 500 ms)**: se o primeiro `Tab` aceitou uma sugestão do histórico (por exemplo `cat README.md`), apertar `Tab` novamente em seguida **reverte a aceitação** e abre o menu com todos os arquivos ou comandos disponíveis.
  - **`Shift+Tab`**: abre o menu diretamente, pulando a sugestão do histórico.
  - **Navegação no menu**: use `↑`, `↓`, `←`, `→` ou `Tab`/`Shift+Tab` para mover o seletor, `Enter` para escolher o item e `Esc` para fechar.

---

### 4. Busca Interativa (`Ctrl+R`) e Histórico por Setas (`↑` / `↓`)

- Pressione **`Ctrl+R`** para abrir a busca inline interativa abaixo do prompt (inicia filtrando pelo diretório atual: `[Diretório]`).
- Dentro da busca, pressione **`Ctrl+R`** novamente ou **`Alt+D`** para alternar instantaneamente entre **`[Diretório]`** e **`[Global]`**.
- Use **`↑`/`↓`** (ou `Ctrl+P`/`Ctrl+N`) para escolher, **`Enter`** para jogar o comando na linha de edição, **`Ctrl+U`** para limpar o filtro e **`Esc`** / **`Ctrl+C`** para cancelar.
- No prompt normal, **`↑`/`↓`** navegam pelos comandos filtrados pelo que já foi digitado (ou pelos comandos mais recentes da pasta atual se a linha estiver vazia).

---

### 5. Produtividade e Navegação Rápida

- **Histórico de diretórios da sessão (`prevd` / `nextd`)**: pressione **`Alt+←`** para voltar à pasta anterior e **`Alt+→`** para avançar (mantém pilha de até 256 pastas visitadas).
- **Inserção rápida de argumentos (`Alt+↑` / `Alt+↓`)**: busca e cicla tokens individuais de comandos recentes direto na posição do cursor.
- **Abreviações expansíveis (`[abbreviations]`)**: expandem automaticamente ao teclar `Espaço` ou `Enter`. Suportam `{}` para posicionar o cursor dentro do comando expandido:
  ```toml
  [abbreviations]
  gst = "git status"
  gc = "git commit -m '{}'"
  ```
- **`auto_cd` e `[suffix_aliases]` (opt-in)**:
  - Com `auto_cd = true`, digitar o caminho de um diretório existente e apertar `Enter` executa `cd -- <dir>` automaticamente.
  - Com `[suffix_aliases]` (ex.: `rs = "nvim"`), digitar `src/main.rs` e apertar `Enter` executa `nvim src/main.rs`.

---

### 6. Syntax Highlighting em Tempo Real

A linha digitada é colorida e validada a cada tecla:
- **Verde**: comando válido (executável no `$PATH`, builtin do Bash, caminho executável ou alias/função carregado automaticamente via OSC 1337)
- **Vermelho**: comando desconhecido / não encontrado
- **Ciano**: flags (`-a`, `--release`)
- **Amarelo**: strings entre aspas simples ou duplas
- **Magenta**: operadores (`|`, `&&`, `||`, `;`, `>`, `<`)
- **Sublinhado**: caminhos e arquivos que realmente existem relativos ao `$PWD`

Inclui suporte completo a quebra multi-linha com largura Unicode (`unicode-width`) e atualização via *Synchronized Output* para eliminar *flicker* durante a digitação.

---

### 7. Segurança, Privacidade, Performance e Armazenamento

- **Armazenamento seguro (`0700` / `0600`) e `rcfile` privado**: o diretório `~/.local/share/gesh` é mantido com permissão **`0700`** e os arquivos `events.jsonl` e `snapshot.bin` em **`0600`** com escrita atômica em arquivos temporários únicos (`.tmp.<pid>.<seq>` + `sync_all` + `rename`). O `rcfile` temporário da sessão fica em diretório privado de runtime (`$XDG_RUNTIME_DIR/gesh` / `~/.local/share/gesh/run`, modo `0700`/`0600`, fora de `/tmp`) e é removido automaticamente ao sair.
- **Proteção com *Bracketed Paste***: durante a edição do prompt, o *Bracketed Paste* impede que quebras de linha em textos colados disparem comandos automaticamente antes da revisão.
- **Secret scrubbing expandido (`scrub_secrets = true`) e `gesh forget`**: impede gravar no histórico comandos com `*_TOKEN=`, `*_SECRET=`, `*_KEY=`, `*_PASSWORD=`, `*_PASSWD=`, `Bearer`, `ghp_`, `gho_`, `github_pat_`, `sk-`, `AKIA`, `glpat-`, `xoxb-`, `xoxp-`, `npm_`, JWTs (`eyJ...`), URLs com credenciais (`scheme://user:pass@host`), chaves privadas PEM (`-----BEGIN ... PRIVATE KEY-----`), `curl -u/--user user:pass`, cabeçalhos `X-API-Key:` / `X-Auth-Token:`, `--password`/`--token`/`--secret`/`-p=` e segredos literais em `gesh_env set`. Para limpar entradas já gravadas, use `gesh forget [--exact] [--dry-run] <padrão>`.
- **Performance, Snapshot v3 e inicialização paralela**: o PTY e o Bash iniciam imediatamente enquanto o motor carrega em paralelo (`RwLock<Engine>`), com compactação em *thread* dedicada em segundo plano e cache `(dir, mtime)` de `$PATH` no `Highlighter`. O **Snapshot v3** (`~/.local/share/gesh/snapshot.bin`) unifica tabelas de strings de comandos e diretórios, combinado com `FxHash`, lookup `O(1)` por `$PWD` e índices auxiliares preguiçosos (`FuzzyIndex` e `StackIndex` sob demanda).
- **Retenção (`gesh gc`) e sincronização entre abas**: sempre que um novo prompt fica pronto, o `gesh` executa `reload_tail` incremental para sincronizar outras abas sem reiniciar o banco; com `gesh gc [--days N] [--max-entries N] [--dry-run]`, você pode podar eventos antigos ou limitar a quantidade máxima mantida no histórico.

---

### 8. Gerenciador de `$PATH` (`gesh_add_path` / `add_path`) e Variáveis/Segredos (`gesh_env` / `load_env`)

Dentro das sessões do `gesh` (via `shell/init.bash`), você ganha dois utilitários ergonômicos estilo Fish para gerenciar o `$PATH` e carregar variáveis/segredos sem editar `~/.bashrc` manualmente nem expor tokens no histórico ou em argumentos de processo:

#### `$PATH` persistente (`gesh_add_path`, alias curto `add_path`)

Adiciona, reposiciona ou remove diretórios no `$PATH` atualizando o `Highlighter` em tempo real (via `OSC 1337;gesh_path`) e persistindo em `~/.config/gesh/paths.toml` (respeitando `$XDG_CONFIG_HOME`):

```bash
# Adiciona ao início do $PATH e persiste em ~/.config/gesh/paths.toml
add_path ~/.local/bin
gesh_add_path ~/go/bin

# Flags disponíveis:
add_path -a ~/.cargo/bin     # --append: adiciona ao final em vez do início
add_path -m ~/.local/bin     # --move: reposiciona mesmo se já estiver no $PATH
add_path -s ./node_modules/.bin  # --session: altera apenas a sessão atual
add_path -f ~/bin-futuro     # --force: aceita diretório que ainda não existe
add_path -n ~/outro-bin      # --dry-run: simula sem alterar disco nem $PATH
add_path -r ~/.local/bin     # --rm / --remove: remove da sessão e do paths.toml
add_path -l                  # --list: lista $PATH numerado com tags ([persist:prepend], [persist:append], [sessão], [ausente])
```

#### `.env` e Perfis de Segredos (`gesh_env`, alias curto `load_env`)

Carrega arquivos `.env` de forma segura (parser puro sem execução de shell: `$(...)` e *backticks* permanecem dados literais) e gerencia perfis nomeados em `~/.local/share/gesh/envs/<perfil>.env` (respeitando `$XDG_DATA_HOME`), com diretório restrito em permissão **`0700`** e arquivos gravados atomicamente em **`0600`**:

```bash
# Carrega .env da pasta atual (ou arquivos específicos) para a sessão
load_env
gesh_env load .env .env.local

# Define variável na sessão (omitindo o valor, lê sem eco no terminal)
gesh_env set OPENAI_API_KEY
gesh_env set -p prod STRIPE_KEY          # define na sessão e salva no perfil 'prod' (0600)

# Cola bloco KEY=VAL via stdin (até Ctrl+D) sem passar segredos em argv ou histórico
gesh_env paste
gesh_env paste -p staging

# Gerencia perfis salvos (0700/0600)
gesh_env save prod                       # salva as variáveis gerenciadas ativas da sessão
gesh_env save prod --from .env.prod      # ou importa direto de um arquivo .env
gesh_env use prod                        # carrega o perfil 'prod' na sessão atual
gesh_env profiles                        # lista os perfis salvos (alias: list)
gesh_env rm prod                         # remove o perfil

# Inspeção e reversão limpa na sessão
gesh_env status                          # exibe variáveis ativas mascarando tokens/chaves (ex.: sk-p***8f2a)
gesh_env status --reveal                 # exibe os valores completos
gesh_env unset OPENAI_API_KEY            # remove variável específica
gesh_env unload                          # restaura valores originais anteriores ou remove chaves criadas
```

> Os aliases curtos `add_path` e `load_env` só são criados automaticamente quando não colidem com nenhuma função, alias ou executável já existente no seu `$PATH`.

---

## Referência Rápida de Atalhos no Prompt

### Sugestões e Completion

| Atalho | Ação |
|---|---|
| `Tab` | Aceita a sugestão atual ou completa caminho / abre o menu (pager) |
| `Tab Tab` (≤ 500 ms) | Desfaz a sugestão aceita no 1º `Tab` e abre o menu interativo |
| `Shift+Tab` | Abre diretamente o menu de arquivos ou comandos, ignorando o histórico |
| `→` / `End` / `Ctrl+E` | Aceita a sugestão inteira (quando o cursor está no fim da linha) |
| `Ctrl+→` / `Alt+F` | Aceita apenas a próxima palavra/segmento da sugestão (ou avança palavra) |
| `Alt+N` / `Alt+P` | Cicla entre as sugestões disponíveis (`[1/N]`) |

### Histórico, Busca e Diretórios

| Atalho | Ação |
|---|---|
| `Ctrl+R` | Abre a busca interativa no histórico (pressione `Ctrl+R` ou `Alt+D` dentro dela para alternar `[Diretório]` ↔ `[Global]`) |
| `↑` / `↓` | Navega no histórico filtrado pelo prefixo (ou comandos recentes da pasta se a linha estiver vazia) |
| `Alt+↑` / `Alt+↓` | Cicla e insere argumentos/tokens recentes na posição do cursor |
| `Alt+←` / `Alt+→` | Volta / avança no histórico de diretórios visitados na sessão (`prevd` / `nextd`) |

### Edição de Linha

| Atalho | Ação |
|---|---|
| `Ctrl+A` / `Home` | Move para o início da linha |
| `Ctrl+E` / `End` | Move para o fim da linha (ou aceita sugestão se já estiver no fim) |
| `Ctrl+←` / `Alt+B` | Move para o início da palavra anterior |
| `Ctrl+W` / `Alt+Backspace` | Apaga a palavra anterior |
| `Ctrl+U` / `Ctrl+K` | Apaga até o início / até o fim da linha |
| `Ctrl+D` | Apaga o caractere sob o cursor (ou encerra o shell se a linha estiver vazia) |
| `Ctrl+L` | Limpa a tela |
| `Ctrl+C` | Cancela a linha atual |

---

## Subcomandos da CLI

| Comando | Descrição |
|---|---|
| `gesh` | Inicia uma sessão interativa do Bash com o editor de linha em árvore |
| `gesh config init [--force]` | Cria `~/.config/gesh/config.toml` comentado (`--force` sobrescreve existente) |
| `gesh stats` | Exibe estatísticas do histórico (comandos únicos, diretórios, WAL vs `snapshot.bin`, tops) |
| `gesh compact` | Compacta `events.jsonl` em `snapshot.bin` para acelerar a abertura |
| `gesh forget [--exact] [--dry-run] <padrão>` | Remove retroativamente entradas do histórico que casam com `<padrão>` e recompacta o snapshot |
| `gesh gc [--days N] [--max-entries N] [--dry-run]` | Poda eventos antigos ou excedentes do histórico e recompacta o `snapshot.bin` v3 |
| `gesh import-bash [caminho]` | Importa `~/.bash_history` (ou caminho informado) como seed inicial |
| `gesh import-zsh [caminho]` | Importa `~/.zsh_history` (formato simples ou estendido) |
| `gesh import-fish [caminho]` | Importa `fish_history` (respeitando `$XDG_DATA_HOME`) |
| `gesh suggest <prefixo> [pwd]` | Testa sugestões e pontuações direto pelo terminal |
| `gesh record <pwd> <exit_code> <cmd>` | Registra manualmente um evento no banco de histórico |
| `gesh path <add\|rm\|list\|export>` | Gerencia `$PATH` persistente (`paths.toml`) e emissão POSIX/OSC 1337 |
| `gesh env <load\|parse-stdin\|save\|use\|rm\|profiles\|status>` | Parser seguro de `.env`, perfis `0700`/`0600`, `--from-nul` e mascaramento |
| `gesh init [bash]` | Imprime o script de integração Bash (OSC 7 / 133 / 1337, `gesh_add_path` e `gesh_env`) |
| `gesh --help` | Exibe o resumo de ajuda na linha de comando |

---

## Configuração (`~/.config/gesh/config.toml`)

Gere o arquivo base com `gesh config init`. Todas as opções aceitas pelo motor:

```toml
# Pesos de contexto
weight_exact_dir = 10.0
weight_nearby_dir = 2.0
weight_markov = 6.0
weight_stack = 4.0
weight_global = 1.0

# Penalidade multiplicada quando exit_code != 0
error_penalty = 0.2

# Meia-vida de recência em segundos (padrão: 7 dias)
half_life_secs = 604800.0

# Valida caminhos de `cd` e penaliza leituras de arquivos inexistentes em $PWD
validate_cd_paths = true

# Limite de sugestões e tamanho mínimo para registrar comandos no histórico
max_suggestions = 10
min_command_len = 2

# Bloqueia gravação de comandos contendo tokens, senhas ou chaves de API
scrub_secrets = true

# Completa com busca fuzzy por tokens quando o prefixo retorna poucos itens
fuzzy_fallback = true

# Executa `cd` ao pressionar Enter em um caminho de diretório válido
auto_cd = false

# Mantém sugestões inline restritas ao diretório atual ($PWD); Global fica no Ctrl+R.
# Defina `false` para reativar fallback entre diretórios, stack e histórico global.
strict_dir = true

# Abreviações expandidas ao digitar Espaço ou Enter (suporta `{}` para cursor)
[abbreviations]
# gst = "git status"
# gc = "git commit -m '{}'"

# Aliases por extensão de arquivo ao pressionar Enter
[suffix_aliases]
# rs = "nvim"
# md = "bat"
```

---

## Estrutura do Workspace e Desenvolvimento

- [`crates/engine`](crates/engine) — Motor puro em Rust (`DirTree` com lookup `O(1)`, `RadixTrie`, `FxHash`, *frecency*, Markov de 1ª ordem, índices preguiçosos *fuzzy*/stack, validador de caminhos, *secret scrubbing* expandido, `forget`/`gc` e persistência WAL `0600` + Snapshot v3).
- [`crates/cli`](crates/cli) — Binário `gesh`: inicialização paralela PTY/Bash + motor (`RwLock`), compactação em segundo plano, *Bracketed Paste*, `rcfile` privado `0700`/`0600`, parser OSC 7 / 133 / 1337, editor de linha multi-linha, completion Zsh/Fish, pager multi-coluna, busca `Ctrl+R`, syntax highlighting com cache `(dir, mtime)`, `gesh_add_path` e `gesh_env`.
- [`shell`](shell) — Script de integração Bash (`init.bash`) embutido via `gesh init`.

Comandos úteis de validação:

```bash
# Testes unitários e de integração em todo o workspace
cargo test --workspace

# Lint estrito
cargo clippy --workspace --all-targets -- -D warnings

# Benchmark do motor em Rust
cargo bench -p gesh-engine
```

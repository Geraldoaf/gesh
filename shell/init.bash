# Integração do gesh com o Bash (OSC 7/133/1337, controle de echo, gesh_add_path e gesh_env)

# gesh requer Bash >= 4.4: declare -gA (4.2), [[ -v ]] (4.2), mapfile (4.0) e PS0 (4.4).
# O /bin/bash nativo do macOS é 3.2 e não suporta este script.
if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] < 404)); then
  printf 'gesh: este script requer Bash >= 4.4 (bash atual: %s).\n' "$BASH_VERSION" >&2
  printf 'gesh: no macOS, instale um Bash novo e deixe-o antes de /bin no PATH:\n' >&2
  printf 'gesh:   brew install bash   # depois abra um novo terminal e rode "gesh" de novo\n' >&2
  return 1 2>/dev/null || exit 1
fi

if [[ -z "${_GESH_ENV_HELPERS_LOADED:-}" ]]; then
  _GESH_ENV_HELPERS_LOADED=1
  readonly _GESH_REAL_BIN="${GESH_BIN:-gesh}"

  declare -ga _GESH_ENV_KEYS=()
  declare -gA _GESH_ENV_HAD_PREV=()
  declare -gA _GESH_ENV_PREV_VAL=()
  declare -gA _GESH_ENV_WAS_EXPORTED=()

  __gesh_emit_current_path() {
    local p="${PATH:-}"
    p="${p//$'\r'/}"
    p="${p//$'\n'/}"
    p="${p//$'\e'/}"
    p="${p//$'\a'/}"
    if [[ -n "${_GESH_TOK:-}" ]]; then
      printf '\e]1337;gesh_tok=%s;gesh_path=%s\a' "$_GESH_TOK" "$p"
    else
      printf '\e]1337;gesh_path=%s\a' "$p"
    fi
  }

  __gesh_env_is_forbidden_key() {
    case "${1^^}" in
      _GESH_*|GESH_*|BASH_FUNC_*|LD_*|DYLD_*|\
      HOME|XDG_CONFIG_HOME|XDG_DATA_HOME|XDG_RUNTIME_DIR|XDG_STATE_HOME|\
      ZDOTDIR|TMPDIR|PATH|CDPATH|FPATH|\
      BASH_ENV|ENV|BASH|PROMPT_COMMAND|PROMPT_DIRTRIM|PS0|PS1|PS2|PS3|PS4|\
      IFS|SHELLOPTS|BASHOPTS|GLOBIGNORE|EXECIGNORE|\
      HISTFILE|HISTCONTROL|HISTIGNORE|\
      NODE_OPTIONS|PYTHONPATH|RUBYOPT|PERL5OPT|\
      GLIBC_TUNABLES|GCONV_PATH|HOSTALIASES)
        return 0
        ;;
    esac
    return 1
  }

  __gesh_env_apply_kv() {
    local _GESH_k="$1"
    local _GESH_v="$2"
    [[ "$_GESH_k" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || return 1
    if __gesh_env_is_forbidden_key "$_GESH_k"; then
      printf "gesh_env: variável reservada/protegida '%s' não pode ser alterada.\n" "$_GESH_k" >&2
      return 1
    fi
    local _GESH_decl="" _GESH_flags=""
    _GESH_decl="$(declare -p "$_GESH_k" 2>/dev/null || true)"
    if [[ "$_GESH_decl" =~ ^declare[[:space:]]+([^[:space:]]+)[[:space:]] ]]; then
      _GESH_flags="${BASH_REMATCH[1]}"
      if [[ "$_GESH_flags" != "--" && "$_GESH_flags" == *r* ]]; then
        printf "gesh_env: variável readonly '%s' não pode ser sobrescrita.\n" "$_GESH_k" >&2
        return 1
      fi
    fi
    if [[ -z "${_GESH_ENV_HAD_PREV[$_GESH_k]+x}" ]]; then
      if [[ -v "$_GESH_k" ]]; then
        _GESH_ENV_HAD_PREV["$_GESH_k"]=1
        _GESH_ENV_PREV_VAL["$_GESH_k"]="${!_GESH_k}"
        if [[ "$_GESH_flags" != "--" && "$_GESH_flags" == *x* ]]; then
          _GESH_ENV_WAS_EXPORTED["$_GESH_k"]=1
        else
          _GESH_ENV_WAS_EXPORTED["$_GESH_k"]=0
        fi
      else
        _GESH_ENV_HAD_PREV["$_GESH_k"]=0
        _GESH_ENV_PREV_VAL["$_GESH_k"]=""
        _GESH_ENV_WAS_EXPORTED["$_GESH_k"]=0
      fi
      _GESH_ENV_KEYS+=("$_GESH_k")
    fi
    export "$_GESH_k=$_GESH_v"
  }

  gesh_add_path() {
    local mode="add"
    local show_help=0
    local end_of_flags=0
    local -a passthrough=()
    local arg

    for arg in "$@"; do
      if ((end_of_flags)); then
        passthrough+=("$arg")
        continue
      fi
      case "$arg" in
        --)
          end_of_flags=1
          passthrough+=("$arg")
          ;;
        -h|--help)
          show_help=1
          ;;
        -l|--list)
          mode="list"
          ;;
        -r|--rm|--remove)
          mode="rm"
          ;;
        -*)
          if [[ "$arg" != --* && "$arg" =~ ^-[ahlmrsfn]+$ ]]; then
            if [[ "$arg" == *h* ]]; then
              show_help=1
            elif [[ "$arg" == *l* ]]; then
              mode="list"
            elif [[ "$arg" == *r* ]]; then
              mode="rm"
              local stripped="${arg//r/}"
              if [[ "$stripped" != "-" ]]; then
                passthrough+=("$stripped")
              fi
            else
              passthrough+=("$arg")
            fi
          else
            passthrough+=("$arg")
          fi
          ;;
        *)
          passthrough+=("$arg")
          ;;
      esac
    done

    if ((show_help)); then
      cat <<'EOF'
Uso: gesh_add_path [OPÇÕES] <dir...>

Gerenciador de $PATH estilo Fish (persiste em ~/.config/gesh/paths.toml por padrão).

Opções:
  -a, --append    Adiciona ao final do $PATH em vez do início
  -m, --move      Reposiciona mesmo se o diretório já estiver no $PATH
  -s, --session   Altera apenas o $PATH da sessão atual (não salva em disco)
  -f, --force     Aceita diretórios que ainda não existem
  -n, --dry-run   Simula a alteração sem gravar ou modificar o $PATH
  -r, --rm        Remove o(s) diretório(s) do $PATH da sessão e de paths.toml
  -l, --list      Lista o $PATH atual numerado com tags de origem
  -h, --help      Exibe esta ajuda
EOF
      return 0
    fi

    if [[ "$mode" == "list" ]]; then
      "$_GESH_REAL_BIN" path list
      return $?
    fi

    if (($# == 0)); then
      printf 'Uso: gesh_add_path [-a|-m|-s|-f|-n|-r|-l|-h] <dir...>\n' >&2
      return 2
    fi

    local out="" rc=0
    if ((${#passthrough[@]} > 0)); then
      out="$("$_GESH_REAL_BIN" path "$mode" --shell "${passthrough[@]}")" || rc=$?
    else
      out="$("$_GESH_REAL_BIN" path "$mode" --shell)" || rc=$?
    fi
    if ((rc != 0)); then
      return "$rc"
    fi
    if [[ -n "$out" ]]; then
      eval "$out"
      __gesh_emit_current_path
    fi
  }

  __gesh_env_help() {
    cat <<'EOF'
Uso: gesh_env <subcomando> [argumentos]

Gerenciador rápido de variáveis de ambiente (.env) e perfis com segredos (0600).

Subcomandos:
  load [arquivo...]             Carrega arquivos .env para a sessão (padrão: .env)
  set [-p|--save <perfil>] <K> [VAL] | <K=VAL>
                                Define variável na sessão (sem VAL, lê sem eco)
  paste [-p|--save <perfil>]    Cola linhas KEY=VAL via stdin até Ctrl+D
  save <perfil> [--from <arq>]  Salva variáveis ativas (ou arquivo) em perfil 0600
  use <perfil>                  Carrega um perfil salvo na sessão atual
  rm <perfil>                   Remove um perfil salvo
  profiles | list               Lista os perfis salvos
  status [--reveal]             Mostra variáveis ativas (mascarando segredos)
  unset <KEY...>                Remove variável(is) da sessão e do rastreamento
  unload                        Restaura valores anteriores ou remove chaves carregadas
  -h, --help                    Exibe esta ajuda
EOF
  }

  gesh_env() {
    local subcmd="${1:-}"
    if [[ -z "$subcmd" ]]; then
      __gesh_env_help >&2
      return 2
    fi
    shift

    case "$subcmd" in
      -h|--help|help)
        __gesh_env_help
        return 0
        ;;
      load)
        local out="" rc=0
        if (($# > 0)); then
          out="$("$_GESH_REAL_BIN" env load --shell "$@")" || rc=$?
        else
          out="$("$_GESH_REAL_BIN" env load --shell)" || rc=$?
        fi
        ((rc == 0)) || return "$rc"
        if [[ -n "$out" ]]; then
          eval "$out"
        fi
        ;;
      set)
        local save_profile=""
        local end_of_flags=0
        local -a pos=()
        while (($# > 0)); do
          local arg="$1"
          shift
          if ((end_of_flags)); then
            pos+=("$arg")
            continue
          fi
          case "$arg" in
            --)
              end_of_flags=1
              ;;
            -p|--save)
              if (($# == 0)); then
                printf 'gesh_env set: faltou nome do perfil após %s.\n' "$arg" >&2
                return 2
              fi
              save_profile="$1"
              shift
              ;;
            --save=*)
              save_profile="${arg#--save=}"
              ;;
            -h|--help)
              __gesh_env_help
              return 0
              ;;
            *)
              pos+=("$arg")
              ;;
          esac
        done

        if ((${#pos[@]} == 0)); then
          printf 'Uso: gesh_env set [-p|--save <perfil>] <KEY> [VAL] | <KEY=VAL>\n' >&2
          return 2
        fi

        local key="" val="" has_val=0
        if [[ "${pos[0]}" == *=* ]]; then
          if ((${#pos[@]} > 1)); then
            printf 'gesh_env set: argumentos extras inesperados após %s.\n' "${pos[0]}" >&2
            return 2
          fi
          key="${pos[0]%%=*}"
          val="${pos[0]#*=}"
          has_val=1
        elif ((${#pos[@]} == 1)); then
          key="${pos[0]}"
        elif ((${#pos[@]} == 2)); then
          key="${pos[0]}"
          val="${pos[1]}"
          has_val=1
        else
          printf 'gesh_env set: muitos argumentos posicionais.\n' >&2
          return 2
        fi

        if [[ ! "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
          printf "gesh_env set: nome de variável inválido '%s'.\n" "$key" >&2
          return 2
        fi
        if __gesh_env_is_forbidden_key "$key"; then
          printf "gesh_env set: variável reservada/protegida '%s' não pode ser alterada.\n" "$key" >&2
          return 1
        fi

        if ((!has_val)); then
          local read_rc=0
          IFS= read -r -s -p "Valor para $key: " val || read_rc=$?
          printf '\n' >&2
          if ((read_rc != 0)) && [[ -z "$val" ]]; then
            printf 'gesh_env set: operação cancelada.\n' >&2
            return 1
          fi
        fi

        __gesh_env_apply_kv "$key" "$val" || return 1
        if [[ -n "$save_profile" ]]; then
          printf '%s\0%s\0' "$key" "$val" | "$_GESH_REAL_BIN" env save "$save_profile" --from-nul --merge || return $?
        fi
        ;;
      paste)
        local save_profile=""
        while (($# > 0)); do
          case "$1" in
            -p|--save)
              if (($# < 2)); then
                printf 'gesh_env paste: faltou nome do perfil após %s.\n' "$1" >&2
                return 2
              fi
              save_profile="$2"
              shift 2
              ;;
            --save=*)
              save_profile="${1#--save=}"
              shift
              ;;
            -h|--help)
              __gesh_env_help
              return 0
              ;;
            *)
              printf 'gesh_env paste: argumento inesperado: %s\n' "$1" >&2
              return 2
              ;;
          esac
        done

        if [[ -t 0 ]]; then
          printf 'Cole linhas KEY=VAL (Ctrl+D para aplicar, Ctrl+C para cancelar):\n' >&2
        fi
        local raw=""
        raw="$(cat)" || return $?
        local out="" rc=0
        if [[ -n "$save_profile" ]]; then
          out="$(printf '%s\n' "$raw" | "$_GESH_REAL_BIN" env parse-stdin --shell --save "$save_profile")" || rc=$?
        else
          out="$(printf '%s\n' "$raw" | "$_GESH_REAL_BIN" env parse-stdin --shell)" || rc=$?
        fi
        ((rc == 0)) || return "$rc"
        if [[ -n "$out" ]]; then
          eval "$out"
        fi
        ;;
      save)
        local has_from=0 arg
        for arg in "$@"; do
          if [[ "$arg" == "--from" || "$arg" == --from=* ]]; then
            has_from=1
            break
          fi
        done
        if ((has_from)); then
          "$_GESH_REAL_BIN" env save "$@"
          return $?
        fi

        local profile="${1:-}"
        if [[ -z "$profile" || $# -ne 1 ]]; then
          printf 'Uso: gesh_env save <perfil> [--from <arquivo>]\n' >&2
          return 2
        fi
        if ((${#_GESH_ENV_KEYS[@]} == 0)); then
          printf 'gesh_env save: nenhuma variável gerenciada ativa na sessão (use --from <arquivo> ou carregue um .env antes).\n' >&2
          return 1
        fi
        {
          local _GESH_k
          for _GESH_k in "${_GESH_ENV_KEYS[@]}"; do
            if [[ -v "$_GESH_k" ]]; then
              printf '%s\0%s\0' "$_GESH_k" "${!_GESH_k}"
            fi
          done
        } | "$_GESH_REAL_BIN" env save "$profile" --from-nul
        ;;
      use)
        local out="" rc=0
        if (($# > 0)); then
          out="$("$_GESH_REAL_BIN" env use --shell "$@")" || rc=$?
        else
          out="$("$_GESH_REAL_BIN" env use --shell)" || rc=$?
        fi
        ((rc == 0)) || return "$rc"
        if [[ -n "$out" ]]; then
          eval "$out"
        fi
        ;;
      rm)
        "$_GESH_REAL_BIN" env rm "$@"
        ;;
      profiles|list)
        "$_GESH_REAL_BIN" env profiles "$@"
        ;;
      status)
        if ((${#_GESH_ENV_KEYS[@]} == 0)); then
          printf 'Nenhuma variável gerenciada ativa.\n'
          return 0
        fi
        {
          local _GESH_k
          for _GESH_k in "${_GESH_ENV_KEYS[@]}"; do
            if [[ -v "$_GESH_k" ]]; then
              printf '%s\0%s\0' "$_GESH_k" "${!_GESH_k}"
            fi
          done
        } | "$_GESH_REAL_BIN" env status --from-nul "$@"
        ;;
      unset)
        if (($# == 0)); then
          printf 'Uso: gesh_env unset <KEY...>\n' >&2
          return 2
        fi
        local _GESH_k
        for _GESH_k in "$@"; do
          if [[ ! "$_GESH_k" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
            printf "gesh_env unset: nome de variável inválido '%s'.\n" "$_GESH_k" >&2
            return 2
          fi
          if __gesh_env_is_forbidden_key "$_GESH_k"; then
            printf "gesh_env unset: variável reservada/protegida '%s' não pode ser removida.\n" "$_GESH_k" >&2
            return 1
          fi
          local _GESH_decl="" _GESH_flags=""
          _GESH_decl="$(declare -p "$_GESH_k" 2>/dev/null || true)"
          if [[ "$_GESH_decl" =~ ^declare[[:space:]]+([^[:space:]]+)[[:space:]] ]]; then
            _GESH_flags="${BASH_REMATCH[1]}"
            if [[ "$_GESH_flags" != "--" && "$_GESH_flags" == *r* ]]; then
              printf "gesh_env unset: variável readonly '%s' não pode ser removida.\n" "$_GESH_k" >&2
              return 1
            fi
          fi
          unset "$_GESH_k"
          unset "_GESH_ENV_HAD_PREV[$_GESH_k]" "_GESH_ENV_PREV_VAL[$_GESH_k]" "_GESH_ENV_WAS_EXPORTED[$_GESH_k]" 2>/dev/null || true
          if ((${#_GESH_ENV_KEYS[@]} > 0)); then
            local -a _GESH_next_keys=()
            local _GESH_item
            for _GESH_item in "${_GESH_ENV_KEYS[@]}"; do
              if [[ "$_GESH_item" != "$_GESH_k" ]]; then
                _GESH_next_keys+=("$_GESH_item")
              fi
            done
            if ((${#_GESH_next_keys[@]} > 0)); then
              _GESH_ENV_KEYS=("${_GESH_next_keys[@]}")
            else
              _GESH_ENV_KEYS=()
            fi
          fi
        done
        ;;
      unload)
        local _GESH_count=0
        if ((${#_GESH_ENV_KEYS[@]} > 0)); then
          local _GESH_k _GESH_decl _GESH_flags
          for _GESH_k in "${_GESH_ENV_KEYS[@]}"; do
            _GESH_decl="$(declare -p "$_GESH_k" 2>/dev/null || true)"
            _GESH_flags=""
            if [[ "$_GESH_decl" =~ ^declare[[:space:]]+([^[:space:]]+)[[:space:]] ]]; then
              _GESH_flags="${BASH_REMATCH[1]}"
              if [[ "$_GESH_flags" != "--" && "$_GESH_flags" == *r* ]]; then
                printf "gesh_env unload: ignorando variável readonly '%s'.\n" "$_GESH_k" >&2
                continue
              fi
            fi
            if [[ "${_GESH_ENV_HAD_PREV[$_GESH_k]:-0}" == "1" ]]; then
              if [[ "${_GESH_ENV_WAS_EXPORTED[$_GESH_k]:-0}" == "1" ]]; then
                export "$_GESH_k=${_GESH_ENV_PREV_VAL[$_GESH_k]:-}"
              else
                printf -v "$_GESH_k" '%s' "${_GESH_ENV_PREV_VAL[$_GESH_k]:-}"
                export -n "$_GESH_k"
              fi
            else
              unset "$_GESH_k"
            fi
            ((_GESH_count += 1))
          done
        fi
        _GESH_ENV_KEYS=()
        unset _GESH_ENV_HAD_PREV _GESH_ENV_PREV_VAL _GESH_ENV_WAS_EXPORTED
        declare -gA _GESH_ENV_HAD_PREV=()
        declare -gA _GESH_ENV_PREV_VAL=()
        declare -gA _GESH_ENV_WAS_EXPORTED=()
        printf 'gesh_env: %d variável(is) restaurada(s)/removida(s).\n' "$_GESH_count" >&2
        ;;
      *)
        printf "gesh_env: subcomando desconhecido '%s'. Use 'gesh_env --help'.\n" "$subcmd" >&2
        return 2
        ;;
    esac
  }

  if ! alias add_path >/dev/null 2>&1 && ! declare -F add_path >/dev/null 2>&1 && ! type -P add_path >/dev/null 2>&1; then
    add_path() { gesh_add_path "$@"; }
  fi
  if ! alias load_env >/dev/null 2>&1 && ! declare -F load_env >/dev/null 2>&1 && ! type -P load_env >/dev/null 2>&1; then
    load_env() { gesh_env load "$@"; }
  fi
fi

if [[ -n "${GESH_ACTIVE:-}" && -z "${_GESH_HOOK_INSTALLED:-}" ]]; then
  _GESH_HOOK_INSTALLED=1
  readonly _GESH_TOK="${_GESH_OSC_TOKEN:-}"
  export -n _GESH_TOK 2>/dev/null || true
  unset _GESH_OSC_TOKEN

  # U8: garante o eco do terminal de volta quando o bash termina dentro do gesh,
  # mesmo que o processo morra com o eco desligado (`stty -echo` em __gesh_precmd).
  __gesh_restore_echo() {
    stty echo </dev/tty 2>/dev/null || stty echo 2>/dev/null || true
  }
  __gesh_restore_echo_and_signal() {
    local sig="$1"
    __gesh_restore_echo
    trap - "$sig"
    kill -s "$sig" "$$" 2>/dev/null
    exit 128
  }
  trap '__gesh_restore_echo' EXIT
  trap '__gesh_restore_echo_and_signal HUP' HUP
  trap '__gesh_restore_echo_and_signal TERM' TERM

  __gesh_urlencode_path() {
    local LC_ALL=C
    local input="$1"
    local len=${#input}
    local i ch hex
    local out=""
    for ((i = 0; i < len; i++)); do
      ch="${input:i:1}"
      case "$ch" in
        [A-Za-z0-9._~/-])
          out+="$ch"
          ;;
        *)
          printf -v hex '%%%02X' "'$ch"
          out+="$hex"
          ;;
      esac
    done
    printf '%s' "$out"
  }

  _GESH_LAST_EXIT=0
  __gesh_capture_exit() {
    _GESH_LAST_EXIT=$?
  }

  __gesh_precmd() {
    local exit_code="${_GESH_LAST_EXIT:-$?}"
    local safe_host="${HOSTNAME:-localhost}"
    safe_host="${safe_host//[^A-Za-z0-9._-]/}"
    if [[ -z "$safe_host" ]]; then
      safe_host="localhost"
    fi
    local encoded_pwd
    encoded_pwd="$(__gesh_urlencode_path "$PWD")"
    if [[ -n "${_GESH_TOK:-}" ]]; then
      # Avisa o motor Rust que o comando anterior terminou + exit_code
      printf '\e]1337;gesh_tok=%s;133;D;%d\a' "$_GESH_TOK" "$exit_code"
      # Informa o diretório atual ($PWD) via OSC 7
      printf '\e]1337;gesh_tok=%s;7;file://%s%s\a' "$_GESH_TOK" "$safe_host" "$encoded_pwd"
    else
      printf '\e]133;D;%d\a' "$exit_code"
      printf '\e]7;file://%s%s\a' "$safe_host" "$encoded_pwd"
    fi
    # Desliga echo do PTY enquanto o Rust edita a linha no prompt
    stty -echo 2>/dev/null
  }

  # Restaura echo antes de executar qualquer comando (garante vim/htop/sudo/read normais)
  PS0='$(stty echo </dev/tty 2>/dev/null)'
  if [[ "${PS2:-}" != *'stty echo'* ]]; then
    PS2="\$(stty echo </dev/tty 2>/dev/null)${PS2:-> }"
  fi

  # Emite OSC 133;B logo ao final do PS1 (depois do Starship renderizar o prompt!)
  __gesh_wrap_prompt() {
    __gesh_precmd
    if [[ "${PS2:-}" != *'stty echo'* ]]; then
      PS2="\$(stty echo </dev/tty 2>/dev/null)${PS2:-> }"
    fi
    if [[ -n "${_GESH_TOK:-}" ]]; then
      if [[ "$PS1" != *"gesh_tok=${_GESH_TOK};133;B"* ]]; then
        PS1="${PS1}\[\e]1337;gesh_tok=${_GESH_TOK};133;B\a\]"
      fi
    elif [[ "$PS1" != *'133;B'* ]]; then
      PS1="${PS1}\[\e]133;B\a\]"
    fi
  }

  if declare -p PROMPT_COMMAND 2>/dev/null | command grep -q '^declare -a '; then
    PROMPT_COMMAND=("__gesh_capture_exit" "${PROMPT_COMMAND[@]}" "__gesh_wrap_prompt")
  elif [[ -n "${PROMPT_COMMAND:-}" ]]; then
    # Remove `;`, espaços e quebras finais para não gerar `;;` (syntax error)
    local _gesh_pc="${PROMPT_COMMAND}"
    while [[ "$_gesh_pc" == *$'\n' || "$_gesh_pc" == *' ' || "$_gesh_pc" == *$'\t' || "$_gesh_pc" == *';' ]]; do
      _gesh_pc="${_gesh_pc%?}"
    done
    if [[ -n "$_gesh_pc" ]]; then
      PROMPT_COMMAND="__gesh_capture_exit; ${_gesh_pc}; __gesh_wrap_prompt"
    else
      PROMPT_COMMAND="__gesh_capture_exit; __gesh_wrap_prompt"
    fi
    unset _gesh_pc
  else
    PROMPT_COMMAND="__gesh_capture_exit; __gesh_wrap_prompt"
  fi

  # Emite uma vez no startup aliases e funções do shell via OSC 1337 (limitado a 2000 nomes)
  __gesh_emit_cmds() {
    local -a _gesh_cmds=()
    if mapfile -t -n 2000 _gesh_cmds < <(compgen -a -A function) 2>/dev/null; then
      if ((${#_gesh_cmds[@]} > 0)); then
        local -a _gesh_clean_cmds=()
        local _gesh_cmd
        for _gesh_cmd in "${_gesh_cmds[@]}"; do
          _gesh_cmd="${_gesh_cmd//$'\r'/}"
          _gesh_cmd="${_gesh_cmd//$'\n'/}"
          _gesh_cmd="${_gesh_cmd//$'\e'/}"
          _gesh_cmd="${_gesh_cmd//$'\a'/}"
          _gesh_cmd="${_gesh_cmd//,/}"
          if [[ -n "$_gesh_cmd" ]]; then
            _gesh_clean_cmds+=("$_gesh_cmd")
          fi
        done
        if ((${#_gesh_clean_cmds[@]} > 0)); then
          local IFS=,
          if [[ -n "${_GESH_TOK:-}" ]]; then
            printf '\e]1337;gesh_tok=%s;gesh_cmds=%s\a' "$_GESH_TOK" "${_gesh_clean_cmds[*]}"
          else
            printf '\e]1337;gesh_cmds=%s\a' "${_gesh_clean_cmds[*]}"
          fi
        fi
      fi
    fi
  }
  __gesh_emit_cmds
  unset -f __gesh_emit_cmds

  # Mescla paths.toml ao $PATH do ~/.bashrc (NVM/Cargo/etc.) e emite OSC 1337;gesh_path inicial
  _gesh_path_export_out=""
  if _gesh_path_export_out="$("$_GESH_REAL_BIN" path export 2>/dev/null)" && [[ -n "$_gesh_path_export_out" ]]; then
    eval "$_gesh_path_export_out" || true
  fi
  __gesh_emit_current_path
  unset _gesh_path_export_out
fi

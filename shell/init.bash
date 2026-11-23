# Integração mínima do ble-rs com o Bash (OSC 7 + OSC 133 + controle de echo)
if [[ -n "${BLE_RS_ACTIVE:-}" && -z "${_BLE_RS_HOOK_INSTALLED:-}" ]]; then
  _BLE_RS_HOOK_INSTALLED=1

  __ble_rs_precmd() {
    local exit_code=$?
    # Avisa o motor Rust que o comando anterior terminou + exit_code
    printf '\e]133;D;%d\a' "$exit_code"
    # Informa o diretório atual ($PWD) via OSC 7
    printf '\e]7;file://%s%s\a' "${HOSTNAME:-localhost}" "$PWD"
    # Desliga echo do PTY enquanto o Rust edita a linha no prompt
    stty -echo 2>/dev/null
  }

  # Restaura echo antes de executar qualquer comando (garante vim/htop/sudo/read normais)
  PS0='$(stty echo </dev/tty 2>/dev/null)'

  # Emite OSC 133;B logo ao final do PS1 (depois do Starship renderizar o prompt!)
  __ble_rs_wrap_prompt() {
    __ble_rs_precmd
    if [[ "$PS1" != *'133;B'* ]]; then
      PS1="${PS1}\[\e]133;B\a\]"
    fi
  }

  if [[ -n "${PROMPT_COMMAND:-}" ]]; then
    PROMPT_COMMAND="${PROMPT_COMMAND}; __ble_rs_wrap_prompt"
  else
    PROMPT_COMMAND="__ble_rs_wrap_prompt"
  fi
fi

# ble-rs

Alternativa em **Rust** ao `ble.sh` para Bash com motor de sugestões em **árvore de 2 níveis** (`DirTree` + `RadixTrie`), ranking por **frecency** (frequência + recência), validação de caminhos para `cd`, syntax highlighting e biblioteca C-FFI (`staticlib`) pronta para embutir no `gesh` via `cgo`.

## Estrutura do Workspace

- `crates/engine` — Motor puro em Rust (`DirTree`, `RadixTrie`, fórmula de `frecency`, validador de `cd`, persistência append-only em `~/.local/share/ble-rs/events.jsonl`).
- `crates/ffi` — Wrapper C-ABI (`libble_engine_ffi.a` / `.so` + `include/ble_engine.h`) para embutir direto no `gesh` via `cgo`.
- `crates/cli` — Binário `ble-rs`: PTY wrapper sobre o Bash com integração OSC 7 / OSC 133 (mantém Starship, NVM, aliases, `vim`, `htop`, `Ctrl+C`), *ghost text* e syntax highlighting.

## Build & Uso

```bash
# Compilar em modo release (gera binário ble-rs + libble_engine_ffi.a)
cargo build --release --workspace

# (Opcional) Importar ~/.bash_history como seed inicial do histórico global
./target/release/ble-rs import-bash

# Iniciar sessão Bash com o ble-rs
./target/release/ble-rs
```

### Testar sugestões direto via CLI

```bash
./target/release/ble-rs suggest "cd " "$HOME"
```

## Atalhos no Prompt

| Atalho | Ação |
|---|---|
| `Tab` | Aceita a sugestão da árvore (ou completa arquivos/pastas se não houver sugestão) |
| `→` / `End` / `Ctrl+E` | Aceita a sugestão (quando o cursor está no fim da linha) |
| `Ctrl+→` / `Alt+F` | Aceita apenas a próxima palavra/segmento da sugestão |
| `Alt+N` / `Alt+P` | Cicla entre as sugestões ranqueadas (`[1/N]`) |
| `↑` / `↓` | Navega no histórico filtrado pelo prefixo |
| `Ctrl+W` / `Alt+Backspace` | Apaga palavra anterior |
| `Ctrl+A` / `Ctrl+E` | Início / fim da linha |
| `Ctrl+U` / `Ctrl+K` | Apaga até o início / até o fim |
| `Ctrl+L` | Limpa a tela |
| `Ctrl+C` / `Ctrl+D` | Cancela linha / encerra sessão |

## Embutindo no `gesh` (Go + `cgo`)

Após rodar `cargo build --release --workspace`, a biblioteca estática fica em `target/release/libble_engine_ffi.a` e o header em `crates/ffi/include/ble_engine.h`.

Exemplo mínimo em Go:

```go
package suggest

/*
#cgo CFLAGS: -I/home/geraldo/Documentos/Projetos/ble/crates/ffi/include
#cgo LDFLAGS: -L/home/geraldo/Documentos/Projetos/ble/target/release -lble_engine_ffi -lm -ldl -lpthread
#include <stdlib.h>
#include "ble_engine.h"
*/
import "C"
import (
	"encoding/json"
	"errors"
	"unsafe"
)

type Suggestion struct {
	Command  string  `json:"command"`
	Score    float64 `json:"score"`
	Count    uint32  `json:"count"`
	LastUsed uint64  `json:"last_used"`
	Source   string  `json:"source"`
}

type Engine struct {
	handle *C.BleEngineHandle
}

func New(dbPath string) *Engine {
	cPath := C.CString(dbPath)
	defer C.free(unsafe.Pointer(cPath))
	return &Engine{handle: C.ble_engine_new(cPath)}
}

func (e *Engine) Record(pwd, cmd string, exitCode int) {
	cPwd, cCmd := C.CString(pwd), C.CString(cmd)
	defer C.free(unsafe.Pointer(cPwd))
	defer C.free(unsafe.Pointer(cCmd))
	C.ble_engine_record(e.handle, cPwd, cCmd, C.int(exitCode))
}

func (e *Engine) Suggest(pwd, prefix string, max int) []Suggestion {
	cPwd, cPrefix := C.CString(pwd), C.CString(prefix)
	defer C.free(unsafe.Pointer(cPwd))
	defer C.free(unsafe.Pointer(cPrefix))

	raw := C.ble_engine_suggest_json(e.handle, cPwd, cPrefix, C.size_t(max))
	if raw == nil {
		return nil
	}
	defer C.ble_engine_free_str(raw)

	var out []Suggestion
	_ = json.Unmarshal([]byte(C.GoString(raw)), &out)
	return out
}

// SuggestTopBuf é o fast path zero-alloc para ghost text a cada tecla no `gesh`.
// Passe um buffer `[]byte` reutilizável (ex.: `make([]byte, 256)`); ele evita
// alocação no Rust, serialização JSON e `C.GoString`. Se `buf` for menor que
// `len + 1`, realoca apenas uma vez para o tamanho necessário e devolve o slice
// atualizado para ser reutilizado nas próximas chamadas.
func (e *Engine) SuggestTopBuf(pwd, prefix string, buf []byte) ([]byte, bool) {
	if e.handle == nil {
		return buf[:0], false
	}
	cPwd, cPrefix := C.CString(pwd), C.CString(prefix)
	defer C.free(unsafe.Pointer(cPwd))
	defer C.free(unsafe.Pointer(cPrefix))

	buf = buf[:cap(buf)]
	var outPtr *C.char
	if len(buf) > 0 {
		outPtr = (*C.char)(unsafe.Pointer(&buf[0]))
	}

	n := C.ble_engine_suggest_top_buf(e.handle, cPwd, cPrefix, outPtr, C.size_t(len(buf)))
	if n < 0 {
		needed := int(-n)
		buf = make([]byte, needed)
		outPtr = (*C.char)(unsafe.Pointer(&buf[0]))
		n = C.ble_engine_suggest_top_buf(e.handle, cPwd, cPrefix, outPtr, C.size_t(len(buf)))
	}
	if n <= 0 {
		return buf[:0], false
	}
	return buf[:int(n)], true
}

// Compact grava `snapshot.bin` ao lado de `events.jsonl` para acelerar o próximo startup.
func (e *Engine) Compact() error {
	if C.ble_engine_compact(e.handle) != 0 {
		return errors.New("ble-rs: failed to compact engine snapshot")
	}
	return nil
}

func (e *Engine) Close() {
	if e.handle != nil {
		C.ble_engine_free(e.handle)
		e.handle = nil
	}
}
```

Uso no loop de edição do `gesh` reutilizando um único buffer `[]byte`:

```go
suggestBuf := make([]byte, 256)
if top, ok := eng.SuggestTopBuf(pwd, currentLine, suggestBuf); ok {
	suggestBuf = top // preserva o slice (e capacidade crescida, se houve resize)
	renderGhostText(top)
} else {
	suggestBuf = top // len=0, cap preservada para a próxima tecla
}
```

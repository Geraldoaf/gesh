#ifndef BLE_ENGINE_H
#define BLE_ENGINE_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct BleEngineHandle BleEngineHandle;

/*
 * Cria e carrega o motor de sugestões a partir de `db_path`.
 * Passe NULL ou "" para usar o caminho padrão (~/.local/share/ble-rs/events.jsonl).
 */
BleEngineHandle *ble_engine_new(const char *db_path);

/* Registra a execução de um comando no diretório `pwd` com `exit_code`. */
void ble_engine_record(BleEngineHandle *handle, const char *pwd, const char *cmd, int exit_code);

/*
 * Retorna um JSON array de sugestões ordenadas por frecency:
 * [{"command":"...","score":123.4,"count":10,"last_used":1760000000,"source":"exact_dir"}, ...]
 * Libere o ponteiro retornado com `ble_engine_free_str`.
 */
char *ble_engine_suggest_json(const BleEngineHandle *handle, const char *pwd, const char *prefix, size_t max_results);

/*
 * Fast path sem alocação no heap para a sugestão #1 de `(pwd, prefix)`.
 * Copia a sugestão terminada em '\0' para `out_buf` (capacidade `out_cap`).
 * - Se `handle`, `pwd` ou `prefix` for NULL, ou contiver UTF-8 inválido: retorna 0.
 * - Se nenhuma sugestão for encontrada: grava '\0' em `out_buf[0]`
 *   (quando `out_buf != NULL && out_cap > 0`) e retorna 0.
 * - Se houver sugestão de comprimento `len` bytes:
 *   - Se `out_buf == NULL` ou `out_cap < len + 1`: retorna `-(ptrdiff_t)(len + 1)`.
 *   - Caso contrário: copia os `len` bytes + '\0' e retorna `(ptrdiff_t)len`.
 */
ptrdiff_t ble_engine_suggest_top_buf(
    const BleEngineHandle *handle,
    const char *pwd,
    const char *prefix,
    char *out_buf,
    size_t out_cap
);

/* Libera a string retornada por `ble_engine_suggest_json`. */
void ble_engine_free_str(char *ptr);

/* Libera o motor criado por `ble_engine_new`. */
void ble_engine_free(BleEngineHandle *handle);

/*
 * Compacta o estado atual em disco gravando um snapshot binário (`snapshot.bin`).
 * Retorna 0 em caso de sucesso, ou -1 se `handle` for NULL ou ocorrer erro de I/O.
 */
int ble_engine_compact(BleEngineHandle *handle);

#ifdef __cplusplus
}
#endif

#endif /* BLE_ENGINE_H */

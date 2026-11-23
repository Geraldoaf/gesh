use ble_engine::config::EngineConfig;
use ble_engine::Engine;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::path::PathBuf;

/// Handle opaco para uso via C-FFI (ex.: `cgo` no `gesh`).
pub struct BleEngineHandle {
    engine: Engine,
}

/// Cria e carrega o motor de sugestões a partir de `db_path`.
/// Se `db_path` for NULL ou vazio, usa o caminho padrão (`~/.local/share/ble-rs/events.jsonl`).
/// Retorna NULL em caso de erro de I/O.
#[no_mangle]
pub unsafe extern "C" fn ble_engine_new(db_path: *const c_char) -> *mut BleEngineHandle {
    let engine_res = if db_path.is_null() {
        Engine::open_default()
    } else {
        match CStr::from_ptr(db_path).to_str() {
            Ok(s) if !s.is_empty() => Engine::open(PathBuf::from(s), EngineConfig::default()),
            _ => Engine::open_default(),
        }
    };

    match engine_res {
        Ok(engine) => Box::into_raw(Box::new(BleEngineHandle { engine })),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Registra a execução de um comando em `pwd` com `exit_code`.
#[no_mangle]
pub unsafe extern "C" fn ble_engine_record(
    handle: *mut BleEngineHandle,
    pwd: *const c_char,
    cmd: *const c_char,
    exit_code: c_int,
) {
    if handle.is_null() || pwd.is_null() || cmd.is_null() {
        return;
    }
    let handle = &mut *handle;
    let Ok(pwd_str) = CStr::from_ptr(pwd).to_str() else {
        return;
    };
    let Ok(cmd_str) = CStr::from_ptr(cmd).to_str() else {
        return;
    };
    handle.engine.record(pwd_str, cmd_str, exit_code);
}

/// Consulta até `max_results` sugestões para `(pwd, prefix)`.
/// Retorna uma string JSON (array de `Suggestion`) alocada pelo Rust.
/// O chamador DEVE liberar o ponteiro com `ble_engine_free_str`.
#[no_mangle]
pub unsafe extern "C" fn ble_engine_suggest_json(
    handle: *const BleEngineHandle,
    pwd: *const c_char,
    prefix: *const c_char,
    max_results: usize,
) -> *mut c_char {
    if handle.is_null() || pwd.is_null() || prefix.is_null() {
        return std::ptr::null_mut();
    }
    let handle = &*handle;
    let Ok(pwd_str) = CStr::from_ptr(pwd).to_str() else {
        return std::ptr::null_mut();
    };
    let Ok(prefix_str) = CStr::from_ptr(prefix).to_str() else {
        return std::ptr::null_mut();
    };

    let suggestions = handle.engine.suggest(pwd_str, prefix_str, max_results);
    let json = serde_json::to_string(&suggestions).unwrap_or_else(|_| "[]".to_string());
    match CString::new(json) {
        Ok(cstr) => cstr.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Fast path sem alocação no heap para a sugestão #1 de `(pwd, prefix)`.
///
/// Copia a sugestão terminada em `'\0'` para `out_buf` (capacidade `out_cap`).
/// - Se `handle`, `pwd` ou `prefix` for NULL, ou contiver UTF-8 inválido, retorna `0`.
/// - Se nenhuma sugestão for encontrada, grava `'\0'` em `out_buf[0]`
///   (quando `!out_buf.is_null() && out_cap > 0`) e retorna `0`.
/// - Se houver sugestão de comprimento `len` bytes:
///   - Se `out_buf` for NULL ou `out_cap < len + 1`, retorna `-((len + 1) as isize)`.
///   - Caso contrário, copia os `len` bytes + `'\0'` e retorna `len as isize`.
///
/// # Safety
/// - `handle` deve ser NULL ou um ponteiro válido retornado por `ble_engine_new`.
/// - `pwd` e `prefix` devem ser NULL ou ponteiros válidos para strings C terminadas em `'\0'`.
/// - Quando não NULL, `out_buf` deve ser válido para escrita de até `out_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn ble_engine_suggest_top_buf(
    handle: *const BleEngineHandle,
    pwd: *const c_char,
    prefix: *const c_char,
    out_buf: *mut c_char,
    out_cap: usize,
) -> isize {
    if handle.is_null() || pwd.is_null() || prefix.is_null() {
        return 0;
    }
    let handle = &*handle;
    let Ok(pwd_str) = CStr::from_ptr(pwd).to_str() else {
        return 0;
    };
    let Ok(prefix_str) = CStr::from_ptr(prefix).to_str() else {
        return 0;
    };

    let suggestions = handle.engine.suggest(pwd_str, prefix_str, 1);
    let Some(top) = suggestions.into_iter().next() else {
        if !out_buf.is_null() && out_cap > 0 {
            *out_buf = 0;
        }
        return 0;
    };

    let bytes = top.command.as_bytes();
    let len = bytes.len();
    let Some(needed) = len.checked_add(1).filter(|&n| n <= isize::MAX as usize) else {
        return 0;
    };
    if out_buf.is_null() || out_cap < needed {
        return -(needed as isize);
    }

    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf.cast::<u8>(), len);
    *out_buf.add(len) = 0;
    len as isize
}

/// Libera uma string retornada por `ble_engine_suggest_json`.
#[no_mangle]
pub unsafe extern "C" fn ble_engine_free_str(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = CString::from_raw(ptr);
    }
}

/// Libera o handle do motor criado por `ble_engine_new`.
#[no_mangle]
pub unsafe extern "C" fn ble_engine_free(handle: *mut BleEngineHandle) {
    if !handle.is_null() {
        let _ = Box::from_raw(handle);
    }
}

/// Compacta o estado atual em disco gravando um snapshot binário (`snapshot.bin`).
/// Retorna `0` em caso de sucesso, ou `-1` se `handle` for NULL ou ocorrer erro de I/O.
///
/// # Safety
/// - `handle` deve ser NULL ou um ponteiro válido e exclusivo retornado por `ble_engine_new`.
#[no_mangle]
pub unsafe extern "C" fn ble_engine_compact(handle: *mut BleEngineHandle) -> c_int {
    if handle.is_null() {
        return -1;
    }
    let handle = &mut *handle;
    match handle.engine.compact() {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_roundtrip_record_and_suggest() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");
        let proj = dir.path().join("Projetos");
        std::fs::create_dir(&proj).unwrap();

        let c_db = CString::new(db_path.to_str().unwrap()).unwrap();
        let c_pwd = CString::new(dir.path().to_str().unwrap()).unwrap();
        let c_cmd = CString::new("cd Projetos").unwrap();
        let c_prefix = CString::new("cd ").unwrap();

        unsafe {
            let handle = ble_engine_new(c_db.as_ptr());
            assert!(!handle.is_null());

            ble_engine_record(handle, c_pwd.as_ptr(), c_cmd.as_ptr(), 0);
            let json_ptr = ble_engine_suggest_json(handle, c_pwd.as_ptr(), c_prefix.as_ptr(), 5);
            assert!(!json_ptr.is_null());

            let json = CStr::from_ptr(json_ptr).to_str().unwrap().to_string();
            ble_engine_free_str(json_ptr);
            ble_engine_free(handle);

            assert!(json.contains("\"command\":\"cd Projetos\""), "json={json}");
            assert!(json.contains("\"source\":\"exact_dir\""), "json={json}");
        }
    }

    struct TestHandle {
        _dir: tempfile::TempDir,
        handle: *mut BleEngineHandle,
        c_pwd: CString,
    }

    impl TestHandle {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("events.jsonl");
            let c_db = CString::new(db_path.to_str().unwrap()).unwrap();
            let c_pwd = CString::new(dir.path().to_str().unwrap()).unwrap();
            let handle = unsafe { ble_engine_new(c_db.as_ptr()) };
            assert!(!handle.is_null());
            Self {
                _dir: dir,
                handle,
                c_pwd,
            }
        }

        fn record(&self, cmd: &str) {
            let c_cmd = CString::new(cmd).unwrap();
            unsafe {
                ble_engine_record(self.handle, self.c_pwd.as_ptr(), c_cmd.as_ptr(), 0);
            }
        }
    }

    impl Drop for TestHandle {
        fn drop(&mut self) {
            unsafe {
                ble_engine_free(self.handle);
            }
        }
    }

    #[test]
    fn suggest_top_buf_normal_hit() {
        let th = TestHandle::new();
        let cmd = "cargo test --workspace";
        th.record(cmd);
        let c_prefix = CString::new("cargo ").unwrap();
        let mut buf = vec![b'?' as c_char; 64];

        let ret = unsafe {
            ble_engine_suggest_top_buf(
                th.handle,
                th.c_pwd.as_ptr(),
                c_prefix.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        assert_eq!(ret, cmd.len() as isize);
        assert_eq!(buf[cmd.len()], 0);
        let got = unsafe { CStr::from_ptr(buf.as_ptr()).to_str().unwrap() };
        assert_eq!(got, cmd);
    }

    #[test]
    fn suggest_top_buf_no_hit() {
        let th = TestHandle::new();
        th.record("cargo test");
        let c_prefix = CString::new("git ").unwrap();
        let mut buf = [b'x' as c_char; 16];

        unsafe {
            let ret = ble_engine_suggest_top_buf(
                th.handle,
                th.c_pwd.as_ptr(),
                c_prefix.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
            );
            assert_eq!(ret, 0);
            assert_eq!(buf[0], 0);

            assert_eq!(
                ble_engine_suggest_top_buf(
                    th.handle,
                    th.c_pwd.as_ptr(),
                    c_prefix.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                ),
                0
            );
            assert_eq!(
                ble_engine_suggest_top_buf(
                    th.handle,
                    th.c_pwd.as_ptr(),
                    c_prefix.as_ptr(),
                    buf.as_mut_ptr(),
                    0,
                ),
                0
            );
        }
    }

    #[test]
    fn suggest_top_buf_exact_fit() {
        let th = TestHandle::new();
        let cmd = "git status";
        th.record(cmd);
        let c_prefix = CString::new("git ").unwrap();
        let mut buf = vec![b'x' as c_char; cmd.len() + 1];

        let ret = unsafe {
            ble_engine_suggest_top_buf(
                th.handle,
                th.c_pwd.as_ptr(),
                c_prefix.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        assert_eq!(ret, cmd.len() as isize);
        assert_eq!(buf[cmd.len()], 0);
        let got = unsafe { CStr::from_ptr(buf.as_ptr()).to_str().unwrap() };
        assert_eq!(got, cmd);
    }

    #[test]
    fn suggest_top_buf_too_small() {
        let th = TestHandle::new();
        let cmd = "git status";
        th.record(cmd);
        let c_prefix = CString::new("git ").unwrap();
        let expected = -((cmd.len() + 1) as isize);

        for cap in [0usize, 4, cmd.len()] {
            let mut buf = vec![b'z' as c_char; cap.max(1)];
            let ret = unsafe {
                ble_engine_suggest_top_buf(
                    th.handle,
                    th.c_pwd.as_ptr(),
                    c_prefix.as_ptr(),
                    buf.as_mut_ptr(),
                    cap,
                )
            };
            assert_eq!(ret, expected, "cap={cap}");
            assert!(buf.iter().all(|&b| b == b'z' as c_char));
        }
    }

    #[test]
    fn suggest_top_buf_null_out_buf_size_query() {
        let th = TestHandle::new();
        let cmd = "git status";
        th.record(cmd);
        let c_prefix = CString::new("git ").unwrap();
        let expected = -((cmd.len() + 1) as isize);

        unsafe {
            assert_eq!(
                ble_engine_suggest_top_buf(
                    th.handle,
                    th.c_pwd.as_ptr(),
                    c_prefix.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                ),
                expected
            );
            assert_eq!(
                ble_engine_suggest_top_buf(
                    th.handle,
                    th.c_pwd.as_ptr(),
                    c_prefix.as_ptr(),
                    std::ptr::null_mut(),
                    128,
                ),
                expected
            );
        }
    }

    #[test]
    fn suggest_top_buf_null_inputs_and_invalid_utf8() {
        let th = TestHandle::new();
        th.record("git status");
        let c_prefix = CString::new("git ").unwrap();
        let invalid_utf8 = [0xff_u8 as c_char, 0];
        let mut buf = [b'x' as c_char; 32];

        unsafe {
            assert_eq!(
                ble_engine_suggest_top_buf(
                    std::ptr::null(),
                    th.c_pwd.as_ptr(),
                    c_prefix.as_ptr(),
                    buf.as_mut_ptr(),
                    buf.len(),
                ),
                0
            );
            assert_eq!(
                ble_engine_suggest_top_buf(
                    th.handle,
                    std::ptr::null(),
                    c_prefix.as_ptr(),
                    buf.as_mut_ptr(),
                    buf.len(),
                ),
                0
            );
            assert_eq!(
                ble_engine_suggest_top_buf(
                    th.handle,
                    th.c_pwd.as_ptr(),
                    std::ptr::null(),
                    buf.as_mut_ptr(),
                    buf.len(),
                ),
                0
            );
            assert_eq!(
                ble_engine_suggest_top_buf(
                    th.handle,
                    invalid_utf8.as_ptr(),
                    c_prefix.as_ptr(),
                    buf.as_mut_ptr(),
                    buf.len(),
                ),
                0
            );
            assert_eq!(
                ble_engine_suggest_top_buf(
                    th.handle,
                    th.c_pwd.as_ptr(),
                    invalid_utf8.as_ptr(),
                    buf.as_mut_ptr(),
                    buf.len(),
                ),
                0
            );
        }
    }

    #[test]
    fn compact_creates_snapshot_and_preserves_suggestions_on_reopen() {
        unsafe {
            assert_eq!(ble_engine_compact(std::ptr::null_mut()), -1);
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");
        let snap_path = dir.path().join("snapshot.bin");
        let c_db = CString::new(db_path.to_str().unwrap()).unwrap();
        let c_pwd = CString::new(dir.path().to_str().unwrap()).unwrap();
        let c_cmd1 = CString::new("cargo clippy --workspace").unwrap();
        let c_cmd2 = CString::new("git diff --stat").unwrap();
        let c_prefix1 = CString::new("cargo ").unwrap();
        let c_prefix2 = CString::new("git ").unwrap();

        unsafe {
            let handle = ble_engine_new(c_db.as_ptr());
            assert!(!handle.is_null());

            ble_engine_record(handle, c_pwd.as_ptr(), c_cmd1.as_ptr(), 0);
            ble_engine_record(handle, c_pwd.as_ptr(), c_cmd2.as_ptr(), 0);
            assert!(!snap_path.exists());

            assert_eq!(ble_engine_compact(handle), 0);
            assert!(snap_path.exists());
            ble_engine_free(handle);

            let reopened = ble_engine_new(c_db.as_ptr());
            assert!(!reopened.is_null());

            let mut buf = [0 as c_char; 64];
            let n1 = ble_engine_suggest_top_buf(
                reopened,
                c_pwd.as_ptr(),
                c_prefix1.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
            );
            assert_eq!(n1, "cargo clippy --workspace".len() as isize);
            assert_eq!(
                CStr::from_ptr(buf.as_ptr()).to_str().unwrap(),
                "cargo clippy --workspace"
            );

            let n2 = ble_engine_suggest_top_buf(
                reopened,
                c_pwd.as_ptr(),
                c_prefix2.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
            );
            assert_eq!(n2, "git diff --stat".len() as isize);
            assert_eq!(
                CStr::from_ptr(buf.as_ptr()).to_str().unwrap(),
                "git diff --stat"
            );

            ble_engine_free(reopened);
        }
    }
}

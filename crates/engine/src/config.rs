use serde::{Deserialize, Serialize};
use std::path::Path;

/// Parâmetros de configuração do motor de sugestões.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    /// Peso para comandos executados no diretório exato ($PWD).
    pub weight_exact_dir: f64,
    /// Peso para comandos executados no diretório pai ou diretórios irmãos.
    pub weight_nearby_dir: f64,
    /// Peso para comandos do histórico global.
    pub weight_global: f64,
    /// Fator multiplicador para comandos cujo último exit_code != 0.
    pub error_penalty: f64,
    /// Meia-vida de recência em segundos (padrão: 7 dias).
    /// Valores maiores priorizam frequência; valores menores priorizam recência.
    pub half_life_secs: f64,
    /// Se true, ignora sugestões de `cd <dir>` cujo destino não existe a partir de $PWD.
    pub validate_cd_paths: bool,
    /// Número máximo padrão de sugestões retornadas.
    pub max_suggestions: usize,
    /// Comandos muito curtos ou triviais ignorados no registro (tamanho mínimo).
    pub min_command_len: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            weight_exact_dir: 10.0,
            weight_nearby_dir: 2.0,
            weight_global: 1.0,
            error_penalty: 0.2,
            half_life_secs: 7.0 * 24.0 * 3600.0, // 7 dias
            validate_cd_paths: true,
            max_suggestions: 10,
            min_command_len: 2,
        }
    }
}

impl EngineConfig {
    /// Carrega de um arquivo TOML; se não existir, retorna os padrões.
    pub fn load_or_default(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(content) => toml::from_str(&content).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }
}

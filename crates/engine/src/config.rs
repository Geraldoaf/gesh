use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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
    /// Comandos muito curtos ou triviais ignorados no registro (tamanho mínimo em caracteres).
    pub min_command_len: usize,
    /// Se true, impede gravar comandos contendo tokens, senhas ou chaves de API.
    pub scrub_secrets: bool,
    /// Se true, usa busca fuzzy por tokens quando a busca por prefixo retornar menos que `max_results`.
    pub fuzzy_fallback: bool,
    /// Peso para transições de Markov baseadas no comando anterior.
    pub weight_markov: f64,
    /// Peso para comandos associados à stack do projeto detectada em $PWD.
    pub weight_stack: f64,
    /// Se true, digitar um caminho de diretório existente seguido de Enter executa `cd` automaticamente.
    pub auto_cd: bool,
    /// Se true, restringe sugestões inline à árvore de comandos do diretório atual ($PWD).
    /// O histórico global continua acessível via busca interativa (Ctrl+R).
    pub strict_dir: bool,
    /// Se true, sugere correções ao pressionar Enter para erros de digitação, `cd..` e `ssh ip@usuario`.
    pub correct_commands: bool,
    /// Abreviações expandidas ao digitar espaço ou Enter (ex: `gst = "git status"`).
    pub abbreviations: HashMap<String, String>,
    /// Aliases por sufixo de arquivo (ex: `rs = "nvim"`).
    pub suffix_aliases: HashMap<String, String>,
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
            scrub_secrets: true,
            fuzzy_fallback: true,
            weight_markov: 6.0,
            weight_stack: 4.0,
            auto_cd: false,
            strict_dir: true,
            correct_commands: true,
            abbreviations: HashMap::new(),
            suffix_aliases: HashMap::new(),
        }
    }
}

/// Chaves de nível superior reconhecidas em `config.toml` (espelha os campos de
/// `EngineConfig`; o teste `known_keys_match_engine_config_fields` guarda a sincronia).
const KNOWN_KEYS: &[&str] = &[
    "weight_exact_dir",
    "weight_nearby_dir",
    "weight_global",
    "error_penalty",
    "half_life_secs",
    "validate_cd_paths",
    "max_suggestions",
    "min_command_len",
    "scrub_secrets",
    "fuzzy_fallback",
    "weight_markov",
    "weight_stack",
    "auto_cd",
    "strict_dir",
    "correct_commands",
    "abbreviations",
    "suffix_aliases",
];

fn sanitize_warn_text(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn is_valid_non_negative_float_key(key: &str, value: &toml::Value) -> bool {
    if !matches!(
        key,
        "weight_exact_dir"
            | "weight_nearby_dir"
            | "weight_global"
            | "error_penalty"
            | "half_life_secs"
            | "weight_markov"
            | "weight_stack"
    ) {
        return true;
    }
    match value {
        toml::Value::Float(f) => f.is_finite() && *f >= 0.0,
        toml::Value::Integer(i) => *i >= 0,
        _ => false,
    }
}

impl EngineConfig {
    /// Carrega de um arquivo TOML; se não existir, retorna os padrões.
    /// Chaves desconhecidas (erro de digitação) e valores inválidos são avisadas
    /// no stderr e caem para o padrão individualmente, sem descartar o arquivo.
    pub fn load_or_default(path: &Path) -> Self {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                eprintln!(
                    "gesh: aviso: erro ao ler {} ({}); usando configuração padrão.",
                    sanitize_warn_text(&path.display().to_string()),
                    err
                );
                return Self::default();
            }
        };
        let table: toml::Table = match toml::from_str(&content) {
            Ok(table) => table,
            Err(err) => {
                eprintln!(
                    "gesh: aviso: {} inválido ({}); usando configuração padrão.",
                    sanitize_warn_text(&path.display().to_string()),
                    sanitize_warn_text(&err.to_string())
                );
                return Self::default();
            }
        };

        let (filtered, unknown, invalid) = Self::filter_known_keys(table);
        let safe_path = sanitize_warn_text(&path.display().to_string());
        if !unknown.is_empty() {
            let safe_keys: Vec<String> = unknown.iter().map(|k| sanitize_warn_text(k)).collect();
            eprintln!(
                "gesh: aviso: {safe_path} contém chaves desconhecidas (ignoradas): {}",
                safe_keys.join(", ")
            );
        }
        if !invalid.is_empty() {
            let safe_keys: Vec<String> = invalid.iter().map(|k| sanitize_warn_text(k)).collect();
            eprintln!(
                "gesh: aviso: {safe_path} contém valores inválidos (usando padrão): {}",
                safe_keys.join(", ")
            );
        }

        toml::Value::Table(filtered)
            .try_into()
            .unwrap_or_else(|err| {
                eprintln!(
                    "gesh: aviso: {safe_path} inválido ({}); usando configuração padrão.",
                    sanitize_warn_text(&err.to_string())
                );
                Self::default()
            })
    }

    /// Separa a tabela em (chaves válidas, desconhecidas, com valor inválido).
    fn filter_known_keys(table: toml::Table) -> (toml::Table, Vec<String>, Vec<String>) {
        let mut filtered = toml::Table::new();
        let mut unknown = Vec::new();
        let mut invalid = Vec::new();

        for (key, value) in table {
            if !KNOWN_KEYS.contains(&key.as_str()) {
                unknown.push(key);
                continue;
            }
            if !is_valid_non_negative_float_key(&key, &value) {
                invalid.push(key);
                continue;
            }
            let mut single = toml::Table::new();
            single.insert(key.clone(), value.clone());
            if toml::Value::Table(single)
                .try_into::<EngineConfig>()
                .is_ok()
            {
                filtered.insert(key, value);
            } else {
                invalid.push(key);
            }
        }

        (filtered, unknown, invalid)
    }

    /// Retorna um template TOML comentado com todas as opções padrão.
    pub fn default_toml_template() -> &'static str {
        r#"# Configuração padrão do gesh (~/.config/gesh/config.toml)
# Default gesh configuration (~/.config/gesh/config.toml)

# Pesos de contexto / Context weights
weight_exact_dir = 10.0
weight_nearby_dir = 2.0
weight_markov = 6.0
weight_stack = 4.0
weight_global = 1.0

# Penalidade aplicada a comandos que falharam (exit_code != 0)
# Penalty multiplier for commands whose last exit_code != 0
error_penalty = 0.2

# Meia-vida da recência em segundos (padrão: 7 dias) / Recency half-life in seconds
half_life_secs = 604800.0

# Valida caminhos de `cd` e comandos de leitura relativa ao $PWD
# Validate `cd` targets and read commands relative to $PWD
validate_cd_paths = true

# Número máximo padrão de sugestões e tamanho mínimo para gravação
# Default max suggestion count and minimum command length to record
max_suggestions = 10
min_command_len = 2

# Impede persistir tokens, chaves e senhas no histórico
# Prevent recording commands containing tokens, keys, or passwords
scrub_secrets = true

# Ativa busca fuzzy por tokens quando a busca exata por prefixo retorna poucos resultados
# Enable token-based fuzzy fallback when exact prefix search returns < max_results
fuzzy_fallback = true

# Executa `cd <dir>` automaticamente ao pressionar Enter em um caminho de diretório válido
# Automatically `cd` when pressing Enter on a valid directory path
auto_cd = false

# Mantém sugestões inline restritas ao histórico do diretório atual ($PWD); Global fica no Ctrl+R.
# Defina `strict_dir = false` para habilitar fallback entre diretórios, stack e histórico global.
strict_dir = true

# Sugere correções ao pressionar Enter (typos no comando, `cd..` e `ssh ip@usuario`)
# Prompt for command corrections on Enter (command typos, `cd..`, and `ssh ip@user`)
correct_commands = true

# Abreviações expandidas com Espaço/Enter / Abbreviations expanded on Space/Enter
[abbreviations]
# gst = "git status"
# gco = "git checkout"

# Aliases por sufixo de arquivo / Suffix aliases by file extension
[suffix_aliases]
# rs = "nvim"
# md = "bat"
"#
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_toml_template_parses_to_defaults() {
        let parsed: EngineConfig = toml::from_str(EngineConfig::default_toml_template()).unwrap();
        let def = EngineConfig::default();
        assert_eq!(parsed.weight_exact_dir, def.weight_exact_dir);
        assert_eq!(parsed.weight_nearby_dir, def.weight_nearby_dir);
        assert_eq!(parsed.weight_markov, def.weight_markov);
        assert_eq!(parsed.weight_stack, def.weight_stack);
        assert_eq!(parsed.weight_global, def.weight_global);
        assert_eq!(parsed.error_penalty, def.error_penalty);
        assert_eq!(parsed.half_life_secs, def.half_life_secs);
        assert_eq!(parsed.validate_cd_paths, def.validate_cd_paths);
        assert_eq!(parsed.max_suggestions, def.max_suggestions);
        assert_eq!(parsed.min_command_len, def.min_command_len);
        assert_eq!(parsed.scrub_secrets, def.scrub_secrets);
        assert_eq!(parsed.fuzzy_fallback, def.fuzzy_fallback);
        assert_eq!(parsed.auto_cd, def.auto_cd);
        assert_eq!(parsed.strict_dir, def.strict_dir);
        assert_eq!(parsed.correct_commands, def.correct_commands);
        assert!(parsed.abbreviations.is_empty());
        assert!(parsed.suffix_aliases.is_empty());
    }

    #[test]
    fn known_keys_match_engine_config_fields() {
        let value = toml::Value::try_from(EngineConfig::default()).unwrap();
        let table = value.as_table().unwrap();
        let mut actual: Vec<&str> = table.keys().map(String::as_str).collect();
        let mut expected: Vec<&str> = KNOWN_KEYS.to_vec();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn load_or_default_salvages_valid_keys_and_defaults_bad_ones() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"
weight_exact_dir = 5.5
weight_exact_dr = 9.0
weight_global = nan
weight_markov = -2.0
max_suggestions = "many"
auto_cd = true
"#,
        )
        .unwrap();
        let cfg = EngineConfig::load_or_default(&cfg_path);
        let def = EngineConfig::default();
        assert_eq!(cfg.weight_exact_dir, 5.5);
        assert_eq!(cfg.weight_global, def.weight_global);
        assert_eq!(cfg.weight_markov, def.weight_markov);
        assert_eq!(cfg.max_suggestions, def.max_suggestions);
        assert!(cfg.auto_cd);
    }
}

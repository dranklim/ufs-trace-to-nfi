use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("CSV parse error: {0}")]
    Csv(#[from] csv::Error),

    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("Configuration validation error: {0}")]
    Config(String),

    #[error("Invalid GPPA/NAND address: {0}")]
    Address(String),

    #[error("Simulation capacity exhausted: {0}")]
    Capacity(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;

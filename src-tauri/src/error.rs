use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    Message(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{message}")]
    Protocol {
        message: String,
        status: u16,
        code: String,
    },
}

#[derive(Debug, Serialize, Clone)]
pub struct ErrorPayload {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl AppError {
    pub fn payload(&self) -> ErrorPayload {
        ErrorPayload {
            code: self.code().into(),
            message: self.to_string(),
            retryable: self.retryable(),
        }
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::Protocol { status, .. } => *status,
            _ => 500,
        }
    }

    pub fn code(&self) -> &str {
        match self {
            Self::Protocol { code, .. } => code,
            _ => "operation_failed",
        }
    }

    pub fn retryable(&self) -> bool {
        !matches!(self, Self::Protocol { status, .. } if *status < 500)
    }
}

impl serde::Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.payload().serialize(serializer)
    }
}

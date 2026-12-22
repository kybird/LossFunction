//! Runtime broker assembly — the Rust port of build_broker (wiki:
//! deployment-operations). paper+memory stays the safe default (in-process
//! mock, zero network); the KIS backend composes KisAuth + KisRestClient
//! behind a Broker adapter (kis::broker::KisBroker — venue code lives in the
//! kis layer; assembly only selects); live refuses without the double
//! confirmation (already enforced at settings load — assembly re-checks as
//! defense).

use std::sync::Arc;

use crate::config::{KisEnvironment, PaperBackend, Settings, TradingMode};
use crate::kis::auth::{kis_base_url, token_store_path, KisAuth};
use crate::kis::broker::KisBroker;
use crate::kis::rest::KisRestClient;

/// What the runtime assembled, for health reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssembledBroker {
    /// In-process paper broker (zero network).
    Memory,
    /// KIS-backed broker (mock domain for paper, real for live).
    Kis { environment: KisEnvironment },
}

impl AssembledBroker {
    /// The storage realm this assembly trades in — trading state (orders,
    /// fills, positions, audit) persists per realm, so a mode switch can
    /// never surface another mode's positions (2026-12-22 ghost-position
    /// incident). One realm per assembled broker, decided here once.
    pub fn realm(&self) -> &'static str {
        match self {
            AssembledBroker::Memory => "memory",
            AssembledBroker::Kis {
                environment: KisEnvironment::Real,
            } => "real",
            AssembledBroker::Kis {
                environment: KisEnvironment::Mock,
            } => "mock",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AssemblyError {
    #[error("live broker assembly requires live_trading_confirmed=true and kis_environment=real")]
    LiveNotConfirmed,
    #[error("backend {0:?} is not available yet")]
    Unavailable(PaperBackend),
    #[error("paper backend must use the mock KIS domain — refusing a real-domain broker under a paper label")]
    PaperRequiresMockDomain,
    #[error("environment=mock broker assembly requires the mock credential set \
            (KIS_MOCK_APP_KEY / KIS_MOCK_APP_SECRET / KIS_MOCK_ACCOUNT_NUMBER) — \
            the real key set is accepted by the mock domain's quotes and only \
            rejected at order time (EGW02007, 2026-12-21), so an incomplete set \
            is refused at boot. Issue mock credentials from the KIS 모의투자 portal")]
    MockCredentialsMissing,
}

/// The credential set a KIS broker must use for `environment`: mock assembly
/// draws from the dedicated mock set, real assembly from the canonical KIS_*
/// set. The two never cross — the mock order domain cannot be reached with
/// the real key set (or vice versa) without a server-side rejection, so the
/// pairing is enforced here, at the only place credentials are consumed.
fn resolve_kis_credentials(
    settings: &Settings,
    environment: KisEnvironment,
) -> Result<(String, String, String), AssemblyError> {
    match environment {
        KisEnvironment::Real => Ok((
            settings.kis_app_key.expose().to_string(),
            settings.kis_app_secret.expose().to_string(),
            settings.kis_account_number.clone(),
        )),
        KisEnvironment::Mock => {
            let incomplete = settings.kis_mock_app_key.expose().is_empty()
                || settings.kis_mock_app_secret.expose().is_empty()
                || settings.kis_mock_account_number.is_empty();
            if incomplete {
                return Err(AssemblyError::MockCredentialsMissing);
            }
            Ok((
                settings.kis_mock_app_key.expose().to_string(),
                settings.kis_mock_app_secret.expose().to_string(),
                settings.kis_mock_account_number.clone(),
            ))
        }
    }
}

/// Build the venue broker selected by the loaded settings. `None` means the
/// in-process memory backend (no Broker trait object needed for the demo
/// loop; callers use MockBroker directly).
pub fn assemble_broker(
    settings: &Settings,
) -> Result<(Option<Arc<KisBroker>>, AssembledBroker), AssemblyError> {
    match (
        settings.trading_mode,
        settings.paper_backend,
        settings.kis_environment,
    ) {
        (TradingMode::Paper, PaperBackend::Memory, _) => Ok((None, AssembledBroker::Memory)),
        (TradingMode::Paper, PaperBackend::Kis, KisEnvironment::Mock) => {
            let broker = build_kis(settings, KisEnvironment::Mock)?;
            Ok((
                Some(broker),
                AssembledBroker::Kis {
                    environment: KisEnvironment::Mock,
                },
            ))
        }
        // Defense in depth: settings validation already refuses this — if the
        // two ever disagree, refuse here too rather than trade real money.
        (TradingMode::Paper, PaperBackend::Kis, KisEnvironment::Real) => {
            Err(AssemblyError::PaperRequiresMockDomain)
        }
        (TradingMode::Live, PaperBackend::Kis, KisEnvironment::Real) => {
            if !settings.live_trading_confirmed {
                return Err(AssemblyError::LiveNotConfirmed);
            }
            let broker = build_kis(settings, KisEnvironment::Real)?;
            Ok((
                Some(broker),
                AssembledBroker::Kis {
                    environment: KisEnvironment::Real,
                },
            ))
        }
        (TradingMode::Live, _, _) => Err(AssemblyError::LiveNotConfirmed),
    }
}

fn build_kis(
    settings: &Settings,
    environment: KisEnvironment,
) -> Result<Arc<KisBroker>, AssemblyError> {
    let environment_label = match environment {
        KisEnvironment::Real => "real",
        KisEnvironment::Mock => "mock",
    };
    let base_url = kis_base_url(environment_label).to_string();
    let (app_key, app_secret, account_number) = resolve_kis_credentials(settings, environment)?;
    let http = reqwest::Client::new();
    let auth = KisAuth::new(
        base_url.clone(),
        app_key,
        app_secret,
        http.clone(),
    )
    .with_token_store(token_store_path(&settings.database_path, environment_label));
    let rest = KisRestClient::new(
        auth,
        &account_number,
        environment_label,
        base_url,
        http,
        &settings.trading_mode.to_string(),
    )
    .map_err(|_| AssemblyError::Unavailable(PaperBackend::Kis))?;
    Ok(Arc::new(KisBroker::new(rest)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Secret, Settings};

    #[test]
    fn paper_memory_is_default_and_network_free() {
        let settings = Settings::default();
        let (broker, assembled) = assemble_broker(&settings).unwrap();
        assert!(broker.is_none());
        assert_eq!(assembled, AssembledBroker::Memory);
    }

    fn settings_with(
        trading_mode: TradingMode,
        confirmed: bool,
        environment: KisEnvironment,
        backend: PaperBackend,
    ) -> Settings {
        Settings {
            trading_mode,
            live_trading_confirmed: confirmed,
            kis_environment: environment,
            paper_backend: backend,
            kis_account_number: "12345678-01".into(),
            ..Settings::default()
        }
    }

    #[test]
    fn live_without_confirmation_refused() {
        let settings = settings_with(
            TradingMode::Live,
            false,
            KisEnvironment::Real,
            PaperBackend::Kis,
        );
        assert!(matches!(
            assemble_broker(&settings),
            Err(AssemblyError::LiveNotConfirmed)
        ));
    }

    #[test]
    fn live_confirmed_assembles_real_kis() {
        let settings = settings_with(
            TradingMode::Live,
            true,
            KisEnvironment::Real,
            PaperBackend::Kis,
        );
        let (broker, assembled) = assemble_broker(&settings).unwrap();
        assert!(broker.is_some());
        assert_eq!(
            assembled,
            AssembledBroker::Kis {
                environment: KisEnvironment::Real
            }
        );
    }

    /// Defense in depth: even if settings validation regresses, assembly
    /// refuses a real-domain broker under a paper label.
    #[test]
    fn paper_kis_real_domain_refused() {
        let settings = settings_with(
            TradingMode::Paper,
            false,
            KisEnvironment::Real,
            PaperBackend::Kis,
        );
        assert!(matches!(
            assemble_broker(&settings),
            Err(AssemblyError::PaperRequiresMockDomain)
        ));
    }

    #[test]
    fn paper_kis_assembles_mock_domain() {
        let settings = with_mock_credentials(settings_with(
            TradingMode::Paper,
            false,
            KisEnvironment::Mock,
            PaperBackend::Kis,
        ));
        let (broker, assembled) = assemble_broker(&settings).unwrap();
        assert!(broker.is_some());
        assert_eq!(
            assembled,
            AssembledBroker::Kis {
                environment: KisEnvironment::Mock
            }
        );
    }

    /// EGW02007 (2026-12-21): the real key set passes the mock domain's
    /// quotes and is only rejected at order time. A mock assembly without
    /// the dedicated mock set must therefore refuse at boot, never assemble
    /// with the real set.
    #[test]
    fn paper_kis_mock_without_mock_credentials_refused() {
        let settings = settings_with(
            TradingMode::Paper,
            false,
            KisEnvironment::Mock,
            PaperBackend::Kis,
        );
        assert!(matches!(
            assemble_broker(&settings),
            Err(AssemblyError::MockCredentialsMissing)
        ));
    }

    #[test]
    fn mock_environment_selects_mock_credential_set() {
        let settings = with_mock_credentials(settings_with(
            TradingMode::Paper,
            false,
            KisEnvironment::Mock,
            PaperBackend::Kis,
        ));
        let (app_key, _app_secret, account_number) =
            resolve_kis_credentials(&settings, KisEnvironment::Mock).unwrap();
        assert_eq!(app_key, "mock-app-key");
        assert_eq!(account_number, "87654321-01");
    }

    /// Live regression guard: real assembly keeps drawing from the canonical
    /// KIS_* set even when a mock set is present.
    #[test]
    fn real_environment_selects_canonical_credential_set() {
        let settings = with_mock_credentials(settings_with(
            TradingMode::Live,
            true,
            KisEnvironment::Real,
            PaperBackend::Kis,
        ));
        let (app_key, _app_secret, account_number) =
            resolve_kis_credentials(&settings, KisEnvironment::Real).unwrap();
        assert_eq!(app_key, "real-app-key");
        assert_eq!(account_number, "12345678-01");
    }

    fn with_mock_credentials(mut settings: Settings) -> Settings {
        settings.kis_app_key = Secret::new("real-app-key");
        settings.kis_mock_app_key = Secret::new("mock-app-key");
        settings.kis_mock_app_secret = Secret::new("mock-app-secret");
        settings.kis_mock_account_number = "87654321-01".into();
        settings
    }
}

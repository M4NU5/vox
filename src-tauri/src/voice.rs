//! Voice: what the chosen provider and voice can do.
//!
//! Every provider's facts live in one table, [`facts`]. The rest of the app
//! asks a [`Voice`] rather than matching on [`Provider`]: is it ready, which
//! speeds does it take, does the text normaliser apply, can it start early,
//! and where is its API key kept. Synthesis stays with the provider adapters
//! in [`crate::tts`].

use std::ops::RangeInclusive;

use crate::download;
use crate::settings::{self, Provider, Settings};
use crate::tts;

/// A provider and one of its voices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Voice<'a> {
    provider: Provider,
    /// The voice's id, e.g. `af_heart`. Empty when only provider facts are
    /// wanted.
    id: &'a str,
}

/// Whether a voice can read now, and if not, what it's waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// No API key is stored for it.
    NeedsKey,
    /// Its engine or voice data downloads before the first reading.
    NeedsDownload,
    /// Its engine ships with Vox and is gone. Only a reinstall restores it.
    EngineMissing,
}

/// What's on this machine for a voice. A part it doesn't need counts as
/// present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Install {
    pub key: bool,
    pub engine: bool,
    /// The voice data: a Piper voice or the Kokoro model.
    pub data: bool,
}

/// Where a provider's engine comes from, and how to tell it's installed.
enum Engine {
    /// Nothing to install: a web API or the system voice.
    None,
    /// Downloads on first use (Piper).
    Downloaded(fn() -> bool),
    /// Ships next to Vox (Kokoro's vox-engine).
    Bundled(fn() -> bool),
}

/// One provider's row in the table.
struct Facts {
    /// The keychain account holding its API key, if it needs one.
    key_account: Option<&'static str>,
    engine: Engine,
    /// Whether a voice's data is downloaded, for voices that download it.
    data: Option<fn(&str) -> bool>,
    /// The speeds its engine accepts. The system voice has its own rate.
    speeds: Option<(f32, f32)>,
    /// Ids of the English voices, by prefix. The normaliser's rules are
    /// English, and cloud and system voices handle text themselves.
    english: &'static [&'static str],
    /// Starts the engine ahead of a reading, given the voice id. Only a slow
    /// start is worth hiding.
    prepare: Option<fn(&str)>,
}

fn facts(provider: Provider) -> Facts {
    match provider {
        Provider::Openai => Facts {
            key_account: Some("openai_api_key"),
            engine: Engine::None,
            data: None,
            speeds: Some((0.25, 4.0)),
            english: &[],
            prepare: None,
        },
        Provider::Elevenlabs => Facts {
            key_account: Some("elevenlabs_api_key"),
            engine: Engine::None,
            data: None,
            speeds: Some((0.7, 1.2)),
            english: &[],
            prepare: None,
        },
        Provider::Piper => Facts {
            key_account: None,
            engine: Engine::Downloaded(|| download::installed_exe().is_some()),
            data: Some(download::voice_installed),
            speeds: Some((0.5, 2.0)),
            english: &["en_"],
            prepare: None,
        },
        Provider::Kokoro => Facts {
            key_account: None,
            engine: Engine::Bundled(|| tts::kokoro::engine_exe().is_ok()),
            data: Some(|_| download::kokoro_model_installed()),
            speeds: Some((0.5, 2.0)),
            // American and British English.
            english: &["a", "b"],
            prepare: Some(tts::kokoro::prepare),
        },
        Provider::Local => Facts {
            key_account: None,
            engine: Engine::None,
            data: None,
            speeds: None,
            english: &[],
            prepare: None,
        },
    }
}

impl<'a> Voice<'a> {
    pub fn new(provider: Provider, id: &'a str) -> Voice<'a> {
        Voice { provider, id }
    }

    /// The voice `settings` has chosen.
    pub fn of(settings: &'a Settings) -> Voice<'a> {
        let id = match settings.provider {
            Provider::Openai => &settings.openai_voice,
            Provider::Elevenlabs => &settings.elevenlabs_voice_id,
            Provider::Piper => &settings.piper_voice,
            Provider::Kokoro => &settings.kokoro_voice,
            Provider::Local => &settings.local_voice,
        };
        Voice::new(settings.provider, id)
    }

    /// The keychain account holding the provider's API key, if it needs one.
    pub fn key_account(&self) -> Option<&'static str> {
        facts(self.provider).key_account
    }

    /// The speeds the engine accepts, or `None` for the system voice, which
    /// has its own rate.
    pub fn speed_range(&self) -> Option<RangeInclusive<f32>> {
        facts(self.provider).speeds.map(|(min, max)| min..=max)
    }

    /// `speed` clamped to [`Voice::speed_range`]. The system voice's is
    /// left as it is.
    pub fn clamped_speed(&self, speed: f32) -> f32 {
        match self.speed_range() {
            Some(range) => speed.clamp(*range.start(), *range.end()),
            None => speed,
        }
    }

    /// [`Voice::clamped_speed`], rounded to the slider's precision so a
    /// request carries 1.2 rather than f32 noise like 1.2000000476837158.
    pub fn rounded_speed(&self, speed: f32) -> f64 {
        (f64::from(self.clamped_speed(speed)) * 100.0).round() / 100.0
    }

    /// Whether the reading should be normalised: only English Piper and
    /// Kokoro voices get the rules.
    pub fn normalises(&self) -> bool {
        let english = facts(self.provider).english;
        english.iter().any(|prefix| self.id.starts_with(prefix))
    }

    /// Get the engine ready ahead of a likely reading, if it has a slow start
    /// worth hiding. Never downloads anything.
    pub fn prepare(&self) {
        if let Some(prepare) = facts(self.provider).prepare {
            prepare(self.id);
        }
    }

    /// What's installed for this voice. Only checks the parts it needs.
    pub fn install(&self) -> Install {
        let facts = facts(self.provider);
        Install {
            key: facts.key_account.is_none()
                || settings::get_api_key(self.provider).is_some_and(|k| !k.trim().is_empty()),
            engine: match facts.engine {
                Engine::None => true,
                Engine::Downloaded(installed) | Engine::Bundled(installed) => installed(),
            },
            data: facts.data.map_or(true, |installed| installed(self.id)),
        }
    }

    pub fn readiness(&self) -> Readiness {
        readiness(self.provider, self.install())
    }
}

/// A provider with no voice chosen, for the facts that don't depend on one.
impl From<Provider> for Voice<'static> {
    fn from(provider: Provider) -> Voice<'static> {
        Voice::new(provider, "")
    }
}

/// How ready a `provider` voice is, given what's installed.
fn readiness(provider: Provider, install: Install) -> Readiness {
    let facts = facts(provider);
    if facts.key_account.is_some() && !install.key {
        return Readiness::NeedsKey;
    }
    if !install.engine {
        match facts.engine {
            Engine::None => {}
            Engine::Downloaded(_) => return Readiness::NeedsDownload,
            Engine::Bundled(_) => return Readiness::EngineMissing,
        }
    }
    if facts.data.is_some() && !install.data {
        return Readiness::NeedsDownload;
    }
    Readiness::Ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use Provider::*;
    use Readiness::*;

    const NOTHING: Install = Install {
        key: false,
        engine: false,
        data: false,
    };
    const EVERYTHING: Install = Install {
        key: true,
        engine: true,
        data: true,
    };

    struct Row {
        provider: Provider,
        /// What the settings window sends for it.
        name: &'static str,
        key_account: Option<&'static str>,
        speeds: Option<RangeInclusive<f32>>,
        /// Voice ids, each with whether it's normalised.
        normalises: &'static [(&'static str, bool)],
        prepares_early: bool,
        /// Readiness with nothing installed, and with all but the voice data.
        bare: Readiness,
        no_data: Readiness,
    }

    fn table() -> [Row; 5] {
        [
            Row {
                provider: Openai,
                name: "openai",
                key_account: Some("openai_api_key"),
                speeds: Some(0.25..=4.0),
                normalises: &[("alloy", false)],
                prepares_early: false,
                bare: NeedsKey,
                no_data: Ready,
            },
            Row {
                provider: Elevenlabs,
                name: "elevenlabs",
                key_account: Some("elevenlabs_api_key"),
                speeds: Some(0.7..=1.2),
                normalises: &[("21m00Tcm4TlvDq8ikWAM", false)],
                prepares_early: false,
                bare: NeedsKey,
                no_data: Ready,
            },
            Row {
                provider: Piper,
                name: "piper",
                key_account: None,
                speeds: Some(0.5..=2.0),
                normalises: &[("en_US-amy-medium", true), ("es_ES-sharvard-medium", false)],
                prepares_early: false,
                bare: NeedsDownload,
                no_data: NeedsDownload,
            },
            Row {
                provider: Kokoro,
                name: "kokoro",
                key_account: None,
                speeds: Some(0.5..=2.0),
                normalises: &[("af_heart", true), ("bf_emma", true), ("ef_dora", false)],
                prepares_early: true,
                bare: EngineMissing,
                no_data: NeedsDownload,
            },
            Row {
                provider: Local,
                name: "local",
                key_account: None,
                speeds: None,
                normalises: &[("", false), ("en-US", false)],
                prepares_early: false,
                bare: Ready,
                no_data: Ready,
            },
        ]
    }

    #[test]
    fn each_provider_has_its_facts() {
        for row in table() {
            let p = row.provider;
            let parsed: Provider = serde_json::from_value(serde_json::json!(row.name)).unwrap();
            assert_eq!(parsed, p, "{} parses", row.name);
            let voice = Voice::from(p);
            assert_eq!(voice.key_account(), row.key_account, "{p:?} key account");
            assert_eq!(voice.speed_range(), row.speeds, "{p:?} speeds");
            assert_eq!(
                facts(p).prepare.is_some(),
                row.prepares_early,
                "{p:?} early start"
            );
            for &(id, normalised) in row.normalises {
                assert_eq!(Voice::new(p, id).normalises(), normalised, "{p:?} {id}");
            }
            assert_eq!(readiness(p, NOTHING), row.bare, "{p:?} with nothing");
            let no_data = Install {
                data: false,
                ..EVERYTHING
            };
            assert_eq!(readiness(p, no_data), row.no_data, "{p:?} without data");
            assert_eq!(readiness(p, EVERYTHING), Ready, "{p:?} with everything");
        }
    }

    #[test]
    fn the_table_covers_every_provider() {
        let rows: Vec<_> = table().iter().map(|r| r.provider).collect();
        assert_eq!(rows, [Openai, Elevenlabs, Piper, Kokoro, Local]);
    }

    #[test]
    fn speed_is_clamped_to_the_range_and_rounded_for_requests() {
        assert_eq!(Voice::from(Openai).rounded_speed(9.0), 4.0);
        assert_eq!(Voice::from(Openai).rounded_speed(0.1), 0.25);
        assert_eq!(Voice::from(Openai).rounded_speed(1.05), 1.05);
        assert_eq!(Voice::from(Elevenlabs).rounded_speed(2.0), 1.2);
        assert_eq!(Voice::from(Elevenlabs).rounded_speed(1.2), 1.2);
        assert_eq!(Voice::from(Piper).rounded_speed(0.1), 0.5);
        assert_eq!(Voice::from(Kokoro).rounded_speed(1.4), 1.4);
        assert_eq!(Voice::from(Kokoro).rounded_speed(1.234), 1.23);
        // Piper takes the speed unrounded, and the system voice unclamped.
        assert_eq!(Voice::from(Piper).clamped_speed(1.234), 1.234);
        assert_eq!(Voice::from(Piper).clamped_speed(9.0), 2.0);
        assert_eq!(Voice::from(Local).clamped_speed(9.0), 9.0);
    }

    #[test]
    fn the_chosen_voice_comes_from_settings() {
        let mut s = Settings::default();
        for (provider, id) in [
            (Openai, "alloy"),
            (Elevenlabs, "21m00Tcm4TlvDq8ikWAM"),
            (Piper, "en_US-amy-medium"),
            (Kokoro, "af_heart"),
            (Local, ""),
        ] {
            s.provider = provider;
            assert_eq!(Voice::of(&s), Voice::new(provider, id));
        }
    }
}

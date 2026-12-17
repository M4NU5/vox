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

/// A provider and one of its voices, for the facts that depend on the voice.
/// Facts about the provider alone are methods on [`Provider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Voice<'a> {
    provider: Provider,
    /// The voice's id, e.g. `af_heart`. Empty only for the system voice's
    /// default.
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

/// What's set up on this machine for a voice. A part it doesn't need counts
/// as set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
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

/// The facts that don't depend on which voice is chosen.
impl Provider {
    /// The keychain account holding its API key, if it needs one.
    pub fn key_account(self) -> Option<&'static str> {
        facts(self).key_account
    }

    /// Whether it needs no API key, or has one stored.
    pub fn has_key(self) -> bool {
        self.key_account().is_none()
            || settings::get_api_key(self).is_some_and(|k| !k.trim().is_empty())
    }

    /// The speeds its engine accepts, or `None` for the system voice, which
    /// has its own rate.
    pub fn speed_range(self) -> Option<RangeInclusive<f32>> {
        facts(self).speeds.map(|(min, max)| min..=max)
    }

    /// `speed` clamped to [`Provider::speed_range`]. The system voice's is
    /// left as it is.
    pub fn clamped_speed(self, speed: f32) -> f32 {
        match self.speed_range() {
            Some(range) => speed.clamp(*range.start(), *range.end()),
            None => speed,
        }
    }

    /// A change of speed reaches a reading already under way, from its next
    /// chunk. Piper takes its speed when its process starts, and the system
    /// voice has its own rate.
    pub fn live_speed(self) -> bool {
        matches!(
            self,
            Provider::Kokoro | Provider::Openai | Provider::Elevenlabs
        )
    }

    /// [`Provider::clamped_speed`], rounded to the slider's precision so a
    /// request carries 1.2 rather than f32 noise like 1.2000000476837158.
    pub fn rounded_speed(self, speed: f32) -> f64 {
        (f64::from(self.clamped_speed(speed)) * 100.0).round() / 100.0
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

    /// What's set up for this voice. Only checks the parts it needs.
    pub fn setup(&self) -> Setup {
        let facts = facts(self.provider);
        Setup {
            key: self.provider.has_key(),
            engine: match facts.engine {
                Engine::None => true,
                Engine::Downloaded(installed) | Engine::Bundled(installed) => installed(),
            },
            data: facts.data.map_or(true, |installed| installed(self.id)),
        }
    }

    // Nothing reads this yet: it's for the one status command planned for
    // after the settings redesign, which replaces the JS working it out.
    #[allow(dead_code)]
    pub fn readiness(&self) -> Readiness {
        readiness(self.provider, self.setup())
    }
}

/// How ready a `provider` voice is, given what's set up.
fn readiness(provider: Provider, setup: Setup) -> Readiness {
    let facts = facts(provider);
    if facts.key_account.is_some() && !setup.key {
        return Readiness::NeedsKey;
    }
    if !setup.engine {
        match facts.engine {
            Engine::None => {}
            Engine::Downloaded(_) => return Readiness::NeedsDownload,
            Engine::Bundled(_) => return Readiness::EngineMissing,
        }
    }
    if facts.data.is_some() && !setup.data {
        return Readiness::NeedsDownload;
    }
    Readiness::Ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use Provider::*;
    use Readiness::*;

    const NOTHING: Setup = Setup {
        key: false,
        engine: false,
        data: false,
    };
    const EVERYTHING: Setup = Setup {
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
            assert_eq!(p.key_account(), row.key_account, "{p:?} key account");
            assert_eq!(p.speed_range(), row.speeds, "{p:?} speeds");
            let (slowest, fastest) = match &row.speeds {
                Some(range) => (*range.start(), *range.end()),
                None => (0.1, 9.0),
            };
            assert_eq!(p.clamped_speed(0.1), slowest, "{p:?} slowest");
            assert_eq!(p.clamped_speed(9.0), fastest, "{p:?} fastest");
            assert_eq!(
                facts(p).prepare.is_some(),
                row.prepares_early,
                "{p:?} early start"
            );
            for &(id, normalised) in row.normalises {
                assert_eq!(Voice::new(p, id).normalises(), normalised, "{p:?} {id}");
            }
            assert_eq!(readiness(p, NOTHING), row.bare, "{p:?} with nothing");
            let no_data = Setup {
                data: false,
                ..EVERYTHING
            };
            assert_eq!(readiness(p, no_data), row.no_data, "{p:?} without data");
            assert_eq!(readiness(p, EVERYTHING), Ready, "{p:?} with everything");
        }
    }

    #[test]
    fn the_table_has_one_row_per_provider() {
        // A new provider doesn't compile here until it has a row.
        let row = |p: Provider| match p {
            Openai => 0,
            Elevenlabs => 1,
            Piper => 2,
            Kokoro => 3,
            Local => 4,
        };
        let table = table();
        for (i, r) in table.iter().enumerate() {
            assert_eq!(row(r.provider), i, "{:?}", r.provider);
        }
    }

    #[test]
    fn requests_carry_the_speed_rounded() {
        assert_eq!(Openai.rounded_speed(1.05), 1.05);
        assert_eq!(Elevenlabs.rounded_speed(2.0), 1.2);
        assert_eq!(Kokoro.rounded_speed(1.234), 1.23);
        assert_eq!(Kokoro.rounded_speed(1.2), 1.2);
        // Piper takes the clamped speed as it is.
        assert_eq!(Piper.clamped_speed(1.234), 1.234);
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

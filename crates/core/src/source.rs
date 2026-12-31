//! Where the audio comes from for music that is only known by name: tracks from
//! Spotify, TIDAL, Deezer and DJ sets.

use serde::{Deserialize, Serialize};

use crate::cookies::CookieStore;
use crate::platform::Platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioSource {
    /// Let the user choose at the next download.
    #[default]
    Ask,
    /// The best match, wherever it is.
    Auto,
    YoutubeMusic,
    Youtube,
    Soundcloud,
}

impl AudioSource {
    pub const CHOICES: [Self; 4] = [Self::Auto, Self::YoutubeMusic, Self::Youtube, Self::Soundcloud];

    pub fn name(self) -> &'static str {
        match self {
            Self::Ask | Self::Auto => "YouTube or SoundCloud",
            Self::YoutubeMusic => "YouTube Music",
            Self::Youtube => "YouTube",
            Self::Soundcloud => "SoundCloud",
        }
    }

    /// The site to show for music that has no page of its own.
    pub fn platform(self) -> Platform {
        match self {
            Self::Ask | Self::Auto | Self::YoutubeMusic => Platform::YoutubeMusic,
            Self::Youtube => Platform::Youtube,
            Self::Soundcloud => Platform::Soundcloud,
        }
    }
}

/// What a source has to offer with the account that is signed in right now.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SourceView {
    pub source: AudioSource,
    /// The best sound it can deliver: "256 kbps".
    pub quality: &'static str,
    pub detail: &'static str,
    /// Whose account it uses.
    pub account: Option<String>,
    /// How to get more out of it.
    pub tip: Option<&'static str>,
    /// The account that takes.
    pub improve: Option<Platform>,
}

/// All sources to choose from. The figures were measured with real downloads; a site may
/// still have something worse for a particular track.
pub fn views(cookies: &CookieStore) -> Vec<SourceView> {
    const EVERYWHERE: &str = "Looks on YouTube Music first, then on YouTube, then on SoundCloud.";
    const LABELS: &str = "Opus. The official releases, straight from the labels.";
    let view = |source: AudioSource| {
        let site = source.platform();
        let signed_in = cookies.is_signed_in(site);
        let profile = cookies.profile(site).filter(|_| signed_in);
        let premium = profile.as_ref().and_then(|p| p.premium);
        let account = signed_in.then(|| match profile.map(|p| (p.name, p.plan)) {
            Some((Some(name), Some(plan))) => format!("{name}, {plan}"),
            Some((Some(one), None) | (None, Some(one))) => one,
            _ => "signed in".to_owned(),
        });
        // What signing in to YouTube would do for the sources that have the better sound.
        let premium_tip = if cookies.is_signed_out(Platform::Youtube) {
            "YouTube does not accept your sign-in any more. Sign in again to get 256 kbps with Premium."
        } else if signed_in {
            "256 kbps if your account has YouTube Premium; Crate notices that at the first download."
        } else {
            "256 kbps if you sign in with a YouTube Premium account."
        };
        let (quality, detail, tip) = match (source, signed_in, premium) {
            (AudioSource::Soundcloud, false, _) => (
                "160 kbps",
                "AAC. Good for remixes, edits and bootlegs.",
                Some("Sign in to SoundCloud to get the original file where the artist offers it as a download."),
            ),
            (AudioSource::Soundcloud, true, Some(true)) => {
                ("256 kbps", "AAC, or the original file (often WAV) where the artist offers it as a download.", None)
            }
            (AudioSource::Soundcloud, true, _) => {
                ("160 kbps", "AAC, or the original file (often WAV) where the artist offers it as a download.", None)
            }
            (AudioSource::Youtube, ..) => {
                ("160 kbps", "Opus. Has nearly everything, but the sound depends on who uploaded it.", None)
            }
            (AudioSource::YoutubeMusic, _, Some(true)) => {
                ("256 kbps", "AAC or Opus. The official releases, straight from the labels.", None)
            }
            (AudioSource::YoutubeMusic, _, Some(false)) => {
                ("160 kbps", LABELS, Some("256 kbps with YouTube Premium, which this account does not have."))
            }
            (AudioSource::YoutubeMusic, ..) => ("160 kbps", LABELS, Some(premium_tip)),
            (AudioSource::Ask | AudioSource::Auto, _, Some(true)) => ("256 kbps", EVERYWHERE, None),
            (AudioSource::Ask | AudioSource::Auto, _, Some(false)) => ("160 kbps", EVERYWHERE, None),
            (AudioSource::Ask | AudioSource::Auto, ..) => ("160 kbps", EVERYWHERE, Some(premium_tip)),
        };
        // Everything but SoundCloud goes by the account at YouTube.
        let site = if site == Platform::Soundcloud { site } else { Platform::Youtube };
        let improve = (tip.is_some() && !signed_in).then_some(site);
        SourceView { source, quality, detail, account, tip, improve }
    };
    AudioSource::CHOICES.map(view).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cookies::{Cookie, SiteProfile};

    #[tokio::test]
    async fn quality_depends_on_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let cookies = CookieStore::open(dir.path().join("cookies.json"), crate::vault::in_memory(dir.path()));
        let quality = |source: AudioSource| views(&cookies).into_iter().find(|v| v.source == source).unwrap();
        assert_eq!(quality(AudioSource::YoutubeMusic).quality, "160 kbps");
        let best = quality(AudioSource::Auto);
        assert_eq!((best.improve, best.account), (Some(Platform::Youtube), None));
        assert!(best.tip.unwrap().contains("if you sign in") && quality(AudioSource::Youtube).improve.is_none());

        let cookie = |name: &str| Cookie {
            http_only: true,
            domain: ".youtube.com".into(),
            path: "/".into(),
            secure: true,
            expires: None,
            name: name.into(),
            value: "x".into(),
        };
        assert!(cookies.accept(Platform::Youtube, vec![cookie("LOGIN_INFO"), cookie("SAPISID")]).await.unwrap());
        assert_eq!(quality(AudioSource::YoutubeMusic).account.as_deref(), Some("signed in"));
        assert!(quality(AudioSource::Auto).improve.is_none());
        let free = SiteProfile { name: Some("me".into()), premium: Some(false), plan: None };
        cookies.confirm(Platform::Youtube, free).unwrap();
        assert_eq!((quality(AudioSource::Auto).quality, quality(AudioSource::Auto).tip), ("160 kbps", None));
        let profile = SiteProfile { name: Some("me".into()), premium: Some(true), plan: Some("Premium".into()) };
        cookies.confirm(Platform::Youtube, profile).unwrap();
        let music = quality(AudioSource::YoutubeMusic);
        assert_eq!((music.quality, music.account.as_deref(), music.tip), ("256 kbps", Some("me, Premium"), None));
        assert_eq!(quality(AudioSource::Auto).quality, "256 kbps");
        // Premium sound is only offered on YouTube Music.
        assert_eq!(quality(AudioSource::Youtube).quality, "160 kbps");
        assert_eq!(quality(AudioSource::Soundcloud).account, None);

        // YouTube ended the sign-in: then that is what the user gets to see, not 256 kbps.
        cookies.mark_signed_out(Platform::Youtube).unwrap();
        let best = quality(AudioSource::Auto);
        assert_eq!((best.quality, best.improve), ("160 kbps", Some(Platform::Youtube)));
        assert!(best.account.is_none() && best.tip.unwrap().contains("Sign in again"));
    }
}

//! The services nixflix runs on this host, and how arrtui reaches each one.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ServiceId {
    Sonarr,
    SonarrAnime,
    Radarr,
    Lidarr,
    Prowlarr,
    Sabnzbd,
    Jellyfin,
    Seerr,
    Recyclarr,
}

/// What kind of HTTP API a service speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiKind {
    /// Servarr family, with the API prefix (`/api/v3` or `/api/v1`).
    Arr(&'static str),
    Sabnzbd,
    Jellyfin,
    Seerr,
    /// No HTTP API (Recyclarr is a oneshot on a timer).
    None,
}

impl ServiceId {
    pub const ALL: [ServiceId; 9] = [
        ServiceId::Sonarr,
        ServiceId::SonarrAnime,
        ServiceId::Radarr,
        ServiceId::Lidarr,
        ServiceId::Prowlarr,
        ServiceId::Sabnzbd,
        ServiceId::Jellyfin,
        ServiceId::Seerr,
        ServiceId::Recyclarr,
    ];

    /// Services with a library and queue (Servarr apps that manage media).
    pub const LIBRARIES: [ServiceId; 4] = [
        ServiceId::Sonarr,
        ServiceId::SonarrAnime,
        ServiceId::Radarr,
        ServiceId::Lidarr,
    ];

    /// The systemd unit prefix and nixflix attribute name.
    pub fn name(self) -> &'static str {
        match self {
            ServiceId::Sonarr => "sonarr",
            ServiceId::SonarrAnime => "sonarr-anime",
            ServiceId::Radarr => "radarr",
            ServiceId::Lidarr => "lidarr",
            ServiceId::Prowlarr => "prowlarr",
            ServiceId::Sabnzbd => "sabnzbd",
            ServiceId::Jellyfin => "jellyfin",
            ServiceId::Seerr => "seerr",
            ServiceId::Recyclarr => "recyclarr",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ServiceId::Sonarr => "Sonarr",
            ServiceId::SonarrAnime => "Sonarr anime",
            ServiceId::Radarr => "Radarr",
            ServiceId::Lidarr => "Lidarr",
            ServiceId::Prowlarr => "Prowlarr",
            ServiceId::Sabnzbd => "SABnzbd",
            ServiceId::Jellyfin => "Jellyfin",
            ServiceId::Seerr => "Seerr",
            ServiceId::Recyclarr => "Recyclarr",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            ServiceId::Sonarr => "son",
            ServiceId::SonarrAnime => "ani",
            ServiceId::Radarr => "rad",
            ServiceId::Lidarr => "lid",
            ServiceId::Prowlarr => "prw",
            ServiceId::Sabnzbd => "sab",
            ServiceId::Jellyfin => "jf",
            ServiceId::Seerr => "ser",
            ServiceId::Recyclarr => "rcy",
        }
    }

    pub fn unit(self) -> String {
        format!("{}.service", self.name())
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            ServiceId::Sonarr => Some(8989),
            ServiceId::SonarrAnime => Some(8990),
            ServiceId::Radarr => Some(7878),
            ServiceId::Lidarr => Some(8686),
            ServiceId::Prowlarr => Some(9696),
            ServiceId::Sabnzbd => Some(8080),
            ServiceId::Jellyfin => Some(8096),
            ServiceId::Seerr => Some(5055),
            ServiceId::Recyclarr => None,
        }
    }

    pub fn api(self) -> ApiKind {
        match self {
            ServiceId::Sonarr | ServiceId::SonarrAnime | ServiceId::Radarr => ApiKind::Arr("/api/v3"),
            ServiceId::Lidarr | ServiceId::Prowlarr => ApiKind::Arr("/api/v1"),
            ServiceId::Sabnzbd => ApiKind::Sabnzbd,
            ServiceId::Jellyfin => ApiKind::Jellyfin,
            ServiceId::Seerr => ApiKind::Seerr,
            ServiceId::Recyclarr => ApiKind::None,
        }
    }

    /// Map a systemd unit (`sonarr-anime-setup.service`) to its service by longest name prefix.
    pub fn from_unit(unit: &str) -> Option<ServiceId> {
        let mut best: Option<ServiceId> = None;
        for id in ServiceId::ALL {
            let n = id.name();
            if let Some(rest) = unit.strip_prefix(n)
                && (rest.starts_with('.') || rest.starts_with('-'))
                    && best.is_none_or(|b| b.name().len() < n.len())
                {
                    best = Some(id);
                }
        }
        best
    }
}

impl fmt::Display for ServiceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_mapping_prefers_longest_prefix() {
        assert_eq!(ServiceId::from_unit("sonarr.service"), Some(ServiceId::Sonarr));
        assert_eq!(ServiceId::from_unit("sonarr-setup.service"), Some(ServiceId::Sonarr));
        assert_eq!(ServiceId::from_unit("sonarr-anime.service"), Some(ServiceId::SonarrAnime));
        assert_eq!(
            ServiceId::from_unit("sonarr-anime-rootfolders.service"),
            Some(ServiceId::SonarrAnime)
        );
        assert_eq!(ServiceId::from_unit("recyclarr.timer"), Some(ServiceId::Recyclarr));
        assert_eq!(ServiceId::from_unit("sonarrx.service"), None);
        assert_eq!(ServiceId::from_unit("nginx.service"), None);
    }
}

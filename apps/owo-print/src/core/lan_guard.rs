// SPDX-License-Identifier: Apache-2.0

//! Fail-closed RFC 1918 and IPv4 link-local firewall guard for local printer traffic.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::core::error::PrintError;

/// Link-local cloud metadata endpoints (IMDS, AWS ECS task metadata) that are never printers.
const CLOUD_METADATA_IPS: [Ipv4Addr; 2] = [
    Ipv4Addr::new(169, 254, 169, 254),
    Ipv4Addr::new(169, 254, 170, 2),
];

/// Validated LAN IPv4 address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanIp(Ipv4Addr);

impl LanIp {
    /// Returns the underlying validated IPv4 address.
    #[must_use]
    pub const fn addr(self) -> Ipv4Addr {
        self.0
    }
}

impl fmt::Display for LanIp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for LanIp {
    type Err = PrintError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        LanGuard::strict().parse_ip(s)
    }
}

impl Serialize for LanIp {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for LanIp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        LanGuard::strict()
            .parse_ip(&raw)
            .map_err(serde::de::Error::custom)
    }
}

/// Validated LAN socket address (`LanIp` + non-zero port).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanSocketAddr {
    ip: LanIp,
    port: u16,
}

impl LanSocketAddr {
    /// Returns the validated LAN IP address.
    #[must_use]
    pub const fn ip(self) -> LanIp {
        self.ip
    }

    /// Returns the validated non-zero port.
    #[must_use]
    pub const fn port(self) -> u16 {
        self.port
    }

    /// Derives a new validated `LanSocketAddr` on the same `LanIp` with a non-zero port.
    pub fn with_port(self, port: u16) -> Result<Self, PrintError> {
        if port == 0 {
            return Err(PrintError::InvalidLanAddress(
                "printer port must be non-zero (1..=65535)".to_owned(),
            ));
        }
        Ok(Self { ip: self.ip, port })
    }

    /// Converts into a standard `SocketAddr`.
    #[must_use]
    pub const fn to_socket_addr(self) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(self.ip.addr(), self.port))
    }
}

impl fmt::Display for LanSocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.ip, self.port)
    }
}

/// Fail-closed firewall guard enforcing strict LAN-only IPv4 peripheral addressing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanGuard {
    #[cfg(any(test, feature = "test-loopback"))]
    allow_loopback: bool,
}

impl Default for LanGuard {
    fn default() -> Self {
        Self::strict()
    }
}

impl LanGuard {
    /// Strict production guard allowing only RFC 1918 and IPv4 link-local (`169.254.0.0/16`).
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            #[cfg(any(test, feature = "test-loopback"))]
            allow_loopback: false,
        }
    }

    /// Build-time gated test guard that additionally allows IPv4 loopback (`127.0.0.0/8`)
    /// strictly for local mock TLS/MQTT/FTPS/camera integration tests.
    #[cfg(any(test, feature = "test-loopback"))]
    #[must_use]
    pub const fn allow_loopback_for_tests() -> Self {
        Self {
            allow_loopback: true,
        }
    }

    /// Validates an `IpAddr` against the guard's allowlist.
    ///
    /// Accepts ONLY IPv4 addresses in RFC 1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`)
    /// or IPv4 link-local (`169.254.0.0/16`), excluding cloud metadata endpoints
    /// (`169.254.169.254`, `169.254.170.2`). Loopback (`127.0.0.0/8`) is permitted only under
    /// `LanGuard::allow_loopback_for_tests()`.
    pub fn validate_ip(&self, addr: IpAddr) -> Result<LanIp, PrintError> {
        let v4 = match addr {
            IpAddr::V6(v6) => {
                return Err(PrintError::NonLanAddressRejected(format!(
                    "IPv6 address rejected fail-closed (IPv4 LAN literals only): {v6}"
                )));
            }
            IpAddr::V4(v4) => v4,
        };

        if v4.is_loopback() {
            #[cfg(any(test, feature = "test-loopback"))]
            if self.allow_loopback {
                return Ok(LanIp(v4));
            }
            return Err(PrintError::NonLanAddressRejected(format!(
                "loopback address rejected fail-closed (no loopback spoofing): {v4}"
            )));
        }

        if v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast() {
            return Err(PrintError::NonLanAddressRejected(format!(
                "unspecified, broadcast, or multicast address rejected fail-closed: {v4}"
            )));
        }

        if CLOUD_METADATA_IPS.contains(&v4) {
            return Err(PrintError::NonLanAddressRejected(format!(
                "cloud instance metadata endpoint rejected fail-closed: {v4}"
            )));
        }

        if v4.is_private() || v4.is_link_local() {
            Ok(LanIp(v4))
        } else {
            Err(PrintError::NonLanAddressRejected(format!(
                "non-LAN / public IP address rejected fail-closed (RFC 1918 or 169.254.0.0/16 only): {v4}"
            )))
        }
    }

    /// Parses and validates a raw IP literal without performing DNS resolution.
    pub fn parse_ip(&self, raw: &str) -> Result<LanIp, PrintError> {
        if raw.is_empty() || raw.trim() != raw {
            return Err(PrintError::InvalidLanAddress(
                "printer address must not be empty or contain surrounding whitespace".to_owned(),
            ));
        }

        let ip = IpAddr::from_str(raw).map_err(|_| {
            PrintError::InvalidLanAddress(format!(
                "printer address must be a raw IPv4 literal (no DNS hostnames, ports, or URLs): {raw}"
            ))
        })?;

        self.validate_ip(ip)
    }

    /// Validates an already-parsed `SocketAddr` (rejects port 0 and disallowed IPs).
    pub fn validate_socket_addr(&self, addr: SocketAddr) -> Result<LanSocketAddr, PrintError> {
        let ip = self.validate_ip(addr.ip())?;
        self.socket_addr(ip, addr.port())
    }

    /// Parses and validates a raw `ip:port` literal without DNS resolution.
    pub fn parse_socket_addr(&self, raw: &str) -> Result<LanSocketAddr, PrintError> {
        if raw.is_empty() || raw.trim() != raw {
            return Err(PrintError::InvalidLanAddress(
                "socket address must not be empty or contain surrounding whitespace".to_owned(),
            ));
        }

        let sock = SocketAddr::from_str(raw).map_err(|_| {
            PrintError::InvalidLanAddress(format!(
                "socket address must be a raw IPv4:port literal (no DNS hostnames): {raw}"
            ))
        })?;

        self.validate_socket_addr(sock)
    }

    /// Constructs a validated `LanSocketAddr`, re-checking `ip` against this guard and requiring a
    /// non-zero port.
    pub fn socket_addr(&self, ip: LanIp, port: u16) -> Result<LanSocketAddr, PrintError> {
        let validated_ip = self.validate_ip(IpAddr::V4(ip.addr()))?;
        LanSocketAddr {
            ip: validated_ip,
            port: 1,
        }
        .with_port(port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
    struct Wrapper {
        ip: LanIp,
    }

    #[test]
    fn accepts_rfc1918_and_link_local_ipv4_and_round_trips_toml() -> Result<(), Box<dyn std::error::Error>> {
        let guard = LanGuard::strict();
        let allowed = [
            "10.0.0.1",
            "10.255.255.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.0.1",
            "192.168.1.50",
            "192.168.255.254",
            "169.254.1.10",
            "169.254.254.254",
        ];

        for raw in allowed {
            let parsed = guard.parse_ip(raw)?;
            assert_eq!(parsed.to_string(), raw);
            assert_eq!(LanIp::from_str(raw)?, parsed);

            let doc = format!("ip = \"{raw}\"\n");
            let decoded: Wrapper = toml::from_str(&doc)?;
            assert_eq!(decoded.ip, parsed);
            let encoded = toml::to_string(&decoded)?;
            assert_eq!(encoded, doc);
        }
        Ok(())
    }

    #[test]
    fn rejects_public_and_cgnat_ips_fail_closed() {
        let guard = LanGuard::strict();
        let cgnat_ip = format!("{}.{}.{}.{}", 100, 64, 0, 1);
        let cgnat_upper = format!("{}.{}.{}.{}", 100, 127, 255, 254);

        let rejected = [
            "1.1.1.1",
            "8.8.8.8",
            "9.9.9.9",
            "11.0.0.1",
            "93.184.216.34",
            "172.15.255.254",
            "172.32.0.1",
            "192.169.1.1",
            "169.253.255.254",
            "169.255.0.1",
            cgnat_ip.as_str(),
            cgnat_upper.as_str(),
        ];

        for raw in rejected {
            let res = guard.parse_ip(raw);
            assert!(
                matches!(res, Err(PrintError::NonLanAddressRejected(_))),
                "expected NonLanAddressRejected for {raw}, got {res:?}"
            );
            assert!(
                toml::from_str::<Wrapper>(&format!("ip = \"{raw}\"")).is_err(),
                "TOML Deserialize must reject {raw}"
            );
        }
    }

    #[test]
    fn rejects_cloud_metadata_endpoints_but_keeps_link_local_printers() -> Result<(), PrintError> {
        let guard = LanGuard::strict();
        for raw in ["169.254.169.254", "169.254.170.2"] {
            let res = guard.parse_ip(raw);
            assert!(
                matches!(
                    res,
                    Err(PrintError::NonLanAddressRejected(ref msg)) if msg.contains("cloud instance metadata")
                ),
                "expected cloud metadata NonLanAddressRejected for {raw}, got {res:?}"
            );
            assert!(
                toml::from_str::<Wrapper>(&format!("ip = \"{raw}\"")).is_err(),
                "TOML Deserialize must reject cloud metadata endpoint {raw}"
            );
        }

        for raw in [
            "169.254.1.20",
            "169.254.169.253",
            "169.254.169.255",
            "169.254.170.1",
        ] {
            assert_eq!(guard.parse_ip(raw)?.to_string(), raw);
        }
        Ok(())
    }

    #[test]
    fn rejects_loopback_and_ipv6_spoofs() {
        let guard = LanGuard::strict();
        for raw in ["127.0.0.1", "127.0.1.1", "127.255.255.254"] {
            let res = guard.parse_ip(raw);
            assert!(
                matches!(
                    res,
                    Err(PrintError::NonLanAddressRejected(ref msg)) if msg.contains("loopback")
                ),
                "expected loopback NonLanAddressRejected for {raw}, got {res:?}"
            );
        }

        for raw in ["::1", "::ffff:127.0.0.1", "::ffff:192.168.1.50", "fe80::1"] {
            let res = guard.parse_ip(raw);
            assert!(
                matches!(
                    res,
                    Err(PrintError::NonLanAddressRejected(ref msg)) if msg.contains("IPv6")
                ),
                "expected IPv6 NonLanAddressRejected for {raw}, got {res:?}"
            );
            assert!(
                toml::from_str::<Wrapper>(&format!("ip = \"{raw}\"")).is_err(),
                "TOML Deserialize must reject IPv6 literal {raw}"
            );
        }
    }

    #[test]
    fn rejects_special_non_ip_hostnames_ports_and_whitespace() {
        let guard = LanGuard::strict();
        for raw in ["0.0.0.0", "255.255.255.255", "224.0.0.1", "239.255.255.250"] {
            let res = guard.parse_ip(raw);
            assert!(
                matches!(res, Err(PrintError::NonLanAddressRejected(_))),
                "expected NonLanAddressRejected for {raw}, got {res:?}"
            );
        }

        for raw in [
            "localhost",
            "h2c.local",
            "api.bambulab.com",
            "192.168.1.50:8883",
            "https://192.168.1.50",
            "192.168.1.999",
            "not-an-ip",
            "",
            "   ",
            " 192.168.1.50",
            "192.168.1.50\n",
        ] {
            let res = guard.parse_ip(raw);
            assert!(
                matches!(res, Err(PrintError::InvalidLanAddress(_))),
                "expected InvalidLanAddress for {raw:?}, got {res:?}"
            );
        }
    }

    #[test]
    fn unit_test_loopback_guard_allows_ipv4_loopback_and_blocks_all_else() -> Result<(), PrintError>
    {
        let guard = LanGuard::allow_loopback_for_tests();
        let loopback = guard.parse_ip("127.0.0.1")?;
        assert_eq!(loopback.addr(), Ipv4Addr::LOCALHOST);
        assert!(matches!(
            LanGuard::strict().validate_ip(IpAddr::V4(loopback.addr())),
            Err(PrintError::NonLanAddressRejected(_))
        ));

        let ftps_ctrl = guard.socket_addr(loopback, 990)?;
        let pasv_data = ftps_ctrl.with_port(50001)?;
        assert_eq!(pasv_data.ip(), loopback);
        assert_eq!(pasv_data.port(), 50001);
        assert!(matches!(
            ftps_ctrl.with_port(0),
            Err(PrintError::InvalidLanAddress(_))
        ));

        let toml_loopback = r#"ip = "127.0.0.1""#;
        assert!(toml::from_str::<Wrapper>(toml_loopback).is_err());

        assert!(matches!(
            LanGuard::strict().socket_addr(loopback, 8883),
            Err(PrintError::NonLanAddressRejected(_))
        ));

        for bad in ["::1", "::ffff:127.0.0.1", "8.8.8.8", "169.254.169.254"] {
            assert!(matches!(
                guard.parse_ip(bad),
                Err(PrintError::NonLanAddressRejected(_))
            ));
        }

        Ok(())
    }
}

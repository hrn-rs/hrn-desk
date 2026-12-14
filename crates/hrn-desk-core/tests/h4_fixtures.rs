//! Admin API samples written by the daemon's own tests (`tunnel::tests::admin_api_samples`
//! in hrn), parsed with the desk's types.

use hrn_desk_core::remote::{
    DecidePairingRequest, DecidePairingResponse, DeviceInfo, DeviceKind, DeviceState, PairingDto,
    PairingState, PairingStatusDto, RelayState, RemoteConfigDto, RemoteRoute, RemoteRoutes,
    RemoteStatusDto, RevokeAllResponse,
};

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/h4/", $name, ".json"))
    };
}

fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> T {
    serde_json::from_str(raw).unwrap_or_else(|e| panic!("{e}: {raw}"))
}

#[test]
fn status_without_routes_means_every_route_is_on() {
    let st: RemoteStatusDto = parse(fixture!("status"));
    assert_eq!(st.config.routes, None);
    assert_eq!(st.legacy_bearer, Some(false));
    let relay = st.relay.as_ref().expect("relay");
    assert_eq!(relay.state, RelayState::Off);
    assert_eq!(relay.url, None);
    assert!(st.has_candidate("tailscale"));
    assert_eq!(
        st.config.routes.unwrap_or_default(),
        RemoteRoutes::default()
    );
}

#[test]
fn config_put_roundtrips() {
    let put: RemoteConfigDto = parse(fixture!("config_put_request"));
    assert_eq!(
        put.routes,
        Some(RemoteRoutes {
            lan: true,
            tailscale: true,
            relay: false
        })
    );
    assert_eq!(put.legacy_bearer, Some(false));
    let back: RemoteStatusDto = parse(fixture!("config_put_response"));
    assert_eq!(back.config.routes, put.routes);
    assert_eq!(back.config.relay_token, None);
}

#[test]
fn pairing_create() {
    let p: PairingDto = parse(fixture!("pairing_create_response"));
    assert_eq!(p.id.as_deref(), Some("pr_663b897fffa0e660"));
    assert_eq!(p.route, Some(RemoteRoute::Lan));
    assert_eq!(p.qr.size, 33);
    assert!(p.qr.dark_runs().is_some());
    assert!(p.deep_link.is_empty());
}

#[test]
fn every_long_poll_state() {
    for (raw, state) in [
        (fixture!("pairing_waiting"), PairingState::Waiting),
        (fixture!("pairing_confirm"), PairingState::Confirm),
        (fixture!("pairing_granted"), PairingState::Granted),
        (fixture!("pairing_denied"), PairingState::Denied),
        (fixture!("pairing_expired"), PairingState::Expired),
        (fixture!("pairing_contested"), PairingState::Contested),
        (fixture!("pairing_interrupted"), PairingState::Interrupted),
    ] {
        let st: PairingStatusDto = parse(raw);
        assert_eq!(st.state, state);
        let wire: serde_json::Value = parse(raw);
        assert_eq!(st.state.wire(), wire["state"]);
    }
    let confirm: PairingStatusDto = parse(fixture!("pairing_confirm"));
    let req = confirm.request.expect("request");
    assert_eq!(req.code_display(), "764 464");
    assert_eq!(req.label, "iPhone - Safari");
    let granted: PairingStatusDto = parse(fixture!("pairing_granted"));
    assert_eq!(granted.device_id.as_deref(), Some("dev_6bc93214102ee713"));
}

#[test]
fn decide_devices_and_revoke_all() {
    let req: DecidePairingRequest = parse(fixture!("pairing_decide_request"));
    assert!(req.allow);
    let resp: DecidePairingResponse = parse(fixture!("pairing_decide_response"));
    assert_eq!(resp.state, PairingState::Granted);
    let devices: Vec<DeviceInfo> = parse(fixture!("devices"));
    assert_eq!(devices[0].kind, Some(DeviceKind::E2ee));
    assert_eq!(devices[0].state, Some(DeviceState::Pending));
    assert_eq!(devices[0].platform.as_deref(), Some("ios-pwa"));
    assert_eq!(devices[0].expires_ms, 0);
    let all: RevokeAllResponse = parse(fixture!("revoke_all_response"));
    assert_eq!(all.revoked, 1);
}

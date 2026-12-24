// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Anton (darkcite)

//! One boot-only `POST /info` to a Hyperliquid host. Every Hyperliquid arm's
//! boot uses it (slot 0's, slot 6's, the rehearsal's); it lived in
//! `hyparb_live` until the build profiles, where slot 0's arm can be absent
//! while slot 6's or slot 3's is not. Boot path: may allocate.

use std::sync::Arc;

use rustls::ClientConfig;

/// The boot's `meta` answer (the whole perp universe).
const META_RESP: usize = 1024 * 1024;

/// `meta` and friends for slot 0 and the rehearsal (their builds only).
///
/// POST `body` to `https://host/info` on a fresh boot-only client; the
/// answer's bytes.
#[cfg(feature = "arm-hyperevm")]
pub(crate) fn info_once(
    host: &str,
    body: &[u8],
    tls: Arc<ClientConfig>,
) -> Result<Vec<u8>, String> {
    // COPY: the boot's answer out of the client (≤ 1 MiB, once a boot read)
    // — slot 0's reads (`meta`, `perpDexs`, a builder dex's meta) and the
    // rehearsal's each parse it once and drop it, so the copy is avoidable:
    // kept as it was before XMM XH4f, which moves only its own read onto
    // `info_with` (in place); moving these is slot 0's change.
    info_with(host, body, tls, |b| b.to_vec())
}

/// One boot `/info` post of a request the caller holds, its answer handed to
/// `f` in place (XMM XH4f: the gateway arm parses `meta` inside the client's
/// buffer).
pub(crate) fn info_with<T>(
    host: &str,
    body: &[u8],
    tls: Arc<ClientConfig>,
    f: impl FnOnce(&[u8]) -> T,
) -> Result<T, String> {
    info_rendered(
        host,
        tls,
        |b| {
            if body.len() > b.len() {
                return Err(String::from("request too large"));
            }
            // COPY: a ≤ 256 B boot request the caller holds, into the client's
            // body window — cold, once per boot read: a constant, or slot 0's
            // builder-dex `meta` and the rehearsal's `l2Book`, `format!`ed
            // (slot 0's debt, as `info_once`'s answer copy); rejected: a render
            // in place — `info_rendered` does it, moving those is slot 0's change.
            b[..body.len()].copy_from_slice(body);
            Ok(body.len())
        },
        f,
    )
}

/// One boot `/info` post whose request `render` writes straight into the
/// client's body window, returning its length (XMM XH5b-2: slot 6's
/// `userRole` read — no staging), its answer handed to `f` in place.
pub(crate) fn info_rendered<T>(
    host: &str,
    tls: Arc<ClientConfig>,
    render: impl FnOnce(&mut [u8]) -> Result<usize, String>,
    f: impl FnOnce(&[u8]) -> T,
) -> Result<T, String> {
    let mut http = core_net::HttpsPost::new(host, 443, "/info", tls, 256, META_RESP)
        .map_err(|e| format!("{host}/info: {e}"))?;
    let len = render(http.body_mut())?;
    let (status, r) = http.post(len).map_err(|e| format!("{host}/info: {e}"))?;
    if status != 200 {
        return Err(format!("{host}/info: http status {status}"));
    }
    Ok(f(&http.resp()[r]))
}

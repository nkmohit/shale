#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;

use axum::body::Body;

use axum::http::{Response, StatusCode};

use axum::response::IntoResponse;

use axum::routing::get;

use serde_json::json;

use tokio::net::TcpListener;

use tokio::sync::Mutex;

use shale_providers::updater::{
    ALLOWED_ASSET_REDIRECT_HOSTS, LinuxPackageFormat, MAX_ASSET_REDIRECTS,
    MAX_UPDATE_RESPONSE_BYTES, SemVer, TARGET_LINUX_ARM64, TARGET_LINUX_X86_64, TARGET_MACOS_ARM64,
    TARGET_MACOS_X86_64, TARGET_UNKNOWN, TARGET_WINDOWS_ARM64, TARGET_WINDOWS_X86_64,
    UpdateChecker, UpdateError, UpdateStatus, current_platform_target,
    is_allowed_asset_redirect_host, parse_sha256_sums, platform_target_for, sha256_hex,
    validate_asset_redirect_url, verify_bytes_sha256,
};

#[path = "../support/release_signer.rs"]
mod release_signer;

mod checksums_and_platforms;
mod manifest_signatures;
mod redirects_and_prereleases;

use release_signer::ReleaseSigner;

async fn spawn_mock(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral loopback port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("mock updater server");
    });
    format!("http://{addr}")
}

fn redirect_response(status: StatusCode, location: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("location", location)
        .body(Body::empty())
        .expect("redirect response")
}

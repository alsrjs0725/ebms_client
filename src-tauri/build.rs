include!("../build-support/winfsp_delayload.rs");

fn main() {
    winfsp_delayload();
    embed_licenses();
    tauri_build::build()
}

/// 저장소 루트의 `THIRD_PARTY_LICENSES.html`(cargo about generate로 만든 서드파티 고지)을 exe에 넣는다.
/// 없으면 만드는 방법을 적은 안내 페이지를 넣는다. 릴리스 빌드는 `EBMS_REQUIRE_LICENSES`를 켜서
/// 고지 없이 빌드되지 않게 한다.
fn embed_licenses() {
    println!("cargo:rerun-if-env-changed=EBMS_REQUIRE_LICENSES");
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../THIRD_PARTY_LICENSES.html");
    println!("cargo:rerun-if-changed={}", src.display());
    let out =
        std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("third_party_licenses.html");
    let html = match std::fs::read_to_string(&src) {
        Ok(html) => html,
        Err(e) if std::env::var_os("EBMS_REQUIRE_LICENSES").is_some() => {
            panic!("{}: {e} (cargo about generate --workspace about.hbs -o THIRD_PARTY_LICENSES.html)", src.display())
        }
        Err(_) => "<!doctype html><meta charset=\"utf-8\"><title>EBMS 서드파티 라이선스</title>\
                   <p>개발 빌드라 서드파티 라이선스 고지가 들어 있지 않습니다. 저장소 루트에서 \
                   <code>cargo about generate --workspace about.hbs -o THIRD_PARTY_LICENSES.html</code>을 \
                   실행한 뒤 다시 빌드하세요.</p>"
            .to_string(),
    };
    std::fs::write(out, html).unwrap();
}

// Companion to TestUniverseChannels. No credentials, writes only inside a temporary directory.
use laminara_core::{
    config::ClientConfig,
    paths::LaminaraPaths,
    update::{UpdateTrouble, Verdict},
    Core,
};
use std::env;

#[tokio::main]
async fn main() {
    let args: Vec<_> = env::args().collect();
    let dir = tempfile::tempdir().unwrap();
    let paths = LaminaraPaths {
        config_dir: dir.path().into(),
        data_dir: dir.path().into(),
    };
    let config: ClientConfig = serde_json::from_value(serde_json::json!({
        "schemaVersion": 1, "endpoints": [{"id":"test","baseUrl":args[1]}],
        "serverPublicKeyHex": args[2], "installDir": dir.path()
    }))
    .unwrap();
    let core = Core::new(paths, config).unwrap();
    let result = core.check_release("2.7.0").await;
    match args[3].as_str() {
        "current" => assert!(matches!(result, Ok(Verdict::Current)), "{result:?}"),
        "wrong" => assert!(
            matches!(result, Err(UpdateTrouble::WrongChannel(_))),
            "{result:?}"
        ),
        _ => panic!("expected current or wrong"),
    }
}

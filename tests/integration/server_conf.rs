//! What `doctor` says about the `ov.conf` of a server on this machine.

use super::*;

/// Since 0.4.22 the server ignores a setting that only plugins read; earlier ones refuse to start
/// because of it. Without an answer from the server its version is not known.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_setting_for_plugins_is_a_problem_for_an_old_server_only() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let url = format!("http://{}", server.addr);
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &url, "user-key");
    let conf = paths.ov_home.join("ov.conf");
    let settings = json!({"server": {"url": url}, "antigravity": {"autoRecall": true}});
    fs::write(&conf, settings.to_string()).unwrap();
    let mut envs = worker_envs(temp.path(), &paths);
    let conf = conf.display().to_string();
    envs.push(("OPENVIKING_CONFIG_FILE".to_string(), conf));

    let online: &[&str] = &["doctor", "--json"];
    let offline: &[&str] = &["doctor", "--json", "--offline"];
    for (version, args, level) in [
        ("0.4.21", online, "warn"),
        ("0.4.22", online, "info"),
        ("0.4.22", offline, "warn"),
    ] {
        *mock.health_version.lock().unwrap() = version.to_string();
        let out = run_with(args, &envs);
        let report: Value = serde_json::from_str(&out.stdout).unwrap();
        let sections = report["sections"].as_array().unwrap();
        let levels: Vec<&Value> = sections
            .iter()
            .flat_map(|section| section["findings"].as_array().unwrap())
            .filter(|finding| {
                let title = finding["title"].as_str().unwrap();
                title.contains("`antigravity` block") || title.contains("server.url")
            })
            .map(|finding| &finding["level"])
            .collect();
        assert_eq!(levels, [level, level], "{version} {args:?}: {report:#}");
    }
}

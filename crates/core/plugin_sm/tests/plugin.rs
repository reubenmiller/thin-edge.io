#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;
    use certificate::CloudHttpConfig;
    use plugin_sm::plugin::deserialize_module_info;
    use plugin_sm::plugin::sm_path;
    use plugin_sm::plugin::ExternalPluginCommand;
    use plugin_sm::plugin::Plugin;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tedge_api::SoftwareError;
    use tedge_api::SoftwareModule;
    use tedge_api::SoftwareModuleUpdate;
    use tedge_config::SudoCommandBuilder;
    use tedge_config::TEdgeConfig;
    use tedge_signature::Purpose;
    use tedge_signature::RequiredSignatures;
    use tedge_signature::TrustedKeys;
    use tedge_test_utils::fs::TempTedgeDir;
    use test_case::test_case;

    #[test_case("abc", Some("1.0")  ; "with version")]
    #[test_case("abc",None  ; "without version")]
    fn deserialize_plugin_result(module_name: &str, version: Option<&str>) {
        let mut data = String::from(module_name);
        if let Some(v) = version {
            data.push('\t');
            data.push_str(v);
        }

        let expected_software_list = vec![SoftwareModule {
            name: module_name.into(),
            version: version.map(|s| s.to_string()),
            module_type: Some("test".into()),
            file_path: None,
            url: None,
        }];

        let software_list = deserialize_module_info("test".into(), data.as_bytes()).unwrap();
        assert_eq!(expected_software_list, software_list);
    }

    #[test]
    fn deserialize_plugin_result_with_trailing_tab() {
        let data = "abc\t";

        let expected_software_list = vec![SoftwareModule {
            name: "abc".into(),
            version: None,
            module_type: Some("test".into()),
            file_path: None,
            url: None,
        }];

        let software_list = deserialize_module_info("test".into(), data.as_bytes()).unwrap();
        assert_eq!(expected_software_list, software_list);
    }

    #[tokio::test]
    async fn plugin_call_name_and_path() -> Result<(), anyhow::Error> {
        let dummy_plugin_path = get_dummy_plugin_path();

        let config = TEdgeConfig::load_toml_str("software.max_packages = 100");

        let plugin = ExternalPluginCommand::new(
            "test",
            &dummy_plugin_path,
            SudoCommandBuilder::enabled(false),
            config.software.plugin.max_packages,
            None,
            None,
            config.http.client.auth.identity()?,
            config.cloud_root_certs().await.unwrap(),
            Arc::from(Utf8PathBuf::from("/tmp")),
        );
        assert_eq!(plugin.name, "test");
        assert_eq!(plugin.path, dummy_plugin_path);
        assert_eq!(plugin.max_packages, config.software.plugin.max_packages);
        Ok(())
    }

    #[test]
    fn plugin_check_module_type_both_same() {
        let dummy_plugin_path = get_dummy_plugin_path();

        let plugin = ExternalPluginCommand::new(
            "test",
            dummy_plugin_path,
            SudoCommandBuilder::enabled(false),
            100,
            None,
            None,
            None,
            CloudHttpConfig::test_value(),
            Arc::from(Utf8PathBuf::from("/tmp")),
        );

        let module = SoftwareModule {
            module_type: Some("test".into()),
            name: "test".into(),
            version: None,
            url: None,
            file_path: None,
        };

        // Call plugin check_module_type API to validate if plugin exists.
        let res = plugin.check_module_type(&module);

        // Expect Ok as plugin registry shall return no error. If Ok, no more output to be validated.
        assert_eq!(res, Ok(()));
    }

    #[test]
    fn plugin_check_module_type_both_different() {
        // Create dummy plugin.
        let dummy_plugin_path = get_dummy_plugin_path();

        // Create new plugin in the registry with name `test`.
        let plugin = ExternalPluginCommand::new(
            "test",
            dummy_plugin_path,
            SudoCommandBuilder::enabled(false),
            100,
            None,
            None,
            None,
            CloudHttpConfig::test_value(),
            Arc::from(Utf8PathBuf::from("/tmp")),
        );

        // Create test module with name `test2`.
        let module = SoftwareModule {
            module_type: Some("test2".into()),
            name: "test2".into(),
            version: None,
            url: None,
            file_path: None,
        };

        // Call plugin API to check if the plugin with name `test2` is registered.
        let res = plugin.check_module_type(&module);

        // Plugin is with name `test2` is not registered.
        assert_eq!(
            res,
            Err(SoftwareError::WrongModuleType {
                actual: "test".into(),
                expected: "test2".into()
            })
        );
    }

    #[test]
    fn plugin_check_module_type_default() {
        // Create dummy plugin.
        let dummy_plugin_path = get_dummy_plugin_path();

        let plugin = ExternalPluginCommand::new(
            "test",
            dummy_plugin_path,
            SudoCommandBuilder::enabled(false),
            100,
            None,
            None,
            None,
            CloudHttpConfig::test_value(),
            Arc::from(Utf8PathBuf::from("/tmp")),
        );

        // Create software module without an explicit type.
        let module = SoftwareModule {
            module_type: None,
            name: "test".into(),
            version: None,
            url: None,
            file_path: None,
        };
        let res = plugin.check_module_type(&module);

        // A software module without an explicit type can be handled by any plugin, which in practice is the default plugin.
        assert_eq!(res, Ok(()));
    }

    #[test_case("abc", &Some("1:2.3.4567-8~1234".to_string()), "/tmp", "/tmp/abc_1%3a2.3.4567-8~1234".into() ; "with special character")]
    fn handle_special_characters_in_module_version(
        name: &str,
        version: &Option<String>,
        target_dir_path: &str,
        expected_path: Utf8PathBuf,
    ) {
        let res = sm_path(name, version, target_dir_path.into());

        assert_eq!(res, expected_path);
    }

    #[tokio::test]
    async fn does_not_install_an_unsigned_module_when_a_signature_is_required() {
        let mut server = mockito::Server::new_async().await;
        let _package = server.mock("GET", "/a.deb").with_body("content").create();
        let dir = TempTedgeDir::new();
        let plugin = recording_plugin(&dir).with_required_signatures(RequiredSignatures::new(
            vec![Purpose::SOFTWARE],
            TrustedKeys::new(dir.path()),
        ));

        let url = format!("{}/a.deb", server.url());
        let errors = plugin
            .apply_all(vec![install(&url)], None, dir.path())
            .await;

        assert_eq!(
            errors[0].to_string(),
            "Refused the file of the software module \"a\": The file is not signed, \
             and a signature is required for the purpose 'software'"
        );
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(calls, "prepare\nfinalize\n");
        assert!(!sm_path("a", &None, dir.path()).exists());
    }

    #[tokio::test]
    async fn installs_an_unsigned_module_when_no_signature_is_required() {
        let mut server = mockito::Server::new_async().await;
        let _package = server.mock("GET", "/a.deb").with_body("content").create();
        let dir = TempTedgeDir::new();
        let plugin = recording_plugin(&dir);

        let url = format!("{}/a.deb", server.url());
        let errors = plugin
            .apply_all(vec![install(&url)], None, dir.path())
            .await;

        assert_eq!(errors, []);
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.contains("install a --file"), "{calls}");
    }

    fn install(url: &str) -> SoftwareModuleUpdate {
        SoftwareModuleUpdate::install(SoftwareModule {
            module_type: Some("test".into()),
            name: "a".into(),
            version: None,
            url: Some(url.into()),
            file_path: None,
        })
    }

    /// A plugin which writes its arguments to the file `calls`
    fn recording_plugin(dir: &TempTedgeDir) -> ExternalPluginCommand {
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = update-list ] && exit 1\necho \"$@\" >> '{}/calls'\n",
            dir.path()
        );
        let path = dir
            .file("plugin")
            .with_raw_content(&script)
            .path()
            .to_owned();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        ExternalPluginCommand::new(
            "test",
            path,
            SudoCommandBuilder::enabled(false),
            1000,
            None,
            None,
            None,
            CloudHttpConfig::test_value(),
            Arc::from(dir.path()),
        )
    }

    fn get_dummy_plugin_path() -> PathBuf {
        // To get the plugin binary path we need to find the `target` directory which is 3 levels above the `Cargo.toml` file of the package
        // CARGO_MANIFEST_DIR == ./thin-edge.io/crates/core/plugin_sm
        let dummy_plugin_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent() //./thin-edge.io/crates/core/
            .unwrap()
            .parent() // ./thin-edge.io/crates/
            .unwrap()
            .parent() // ./thin-edge.io/
            .unwrap()
            .join("target/debug/tedge-dummy-plugin");

        dummy_plugin_path
    }
}

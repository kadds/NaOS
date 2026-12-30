use initd_config::{MAX_MANIFEST_BYTES, Manifest, SystemProtocolCatalog, sha256};

#[test]
fn sha256_matches_the_standard_vector() {
    assert_eq!(
        sha256(b"abc"),
        [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ]
    );
}

fn production() -> String {
    String::from_utf8(initd_config::PRODUCTION_MANIFEST.to_vec()).unwrap()
}

fn validate(source: &str) -> Result<initd_config::ValidatedManifest, initd_config::ConfigError> {
    Manifest::parse(source.as_bytes())?.validate(&SystemProtocolCatalog)
}

fn assert_error(source: &str, field: &str, message: &str) {
    let error = validate(source).expect_err("manifest should be rejected");
    assert_eq!(error.field, field, "{error:?}");
    assert!(error.message.contains(message), "{}", error.message);
    assert!(error.line.is_some());
    assert!(error.column.is_some());
}

#[test]
fn production_config_parses_and_hash_changes_when_the_source_changes() {
    let source = production();
    let parsed = Manifest::parse(source.as_bytes()).unwrap();
    let validated = parsed.validate(&SystemProtocolCatalog).unwrap();

    assert_eq!(validated.manifest.services.len(), 18);
    assert!(
        validated
            .manifest
            .services
            .iter()
            .any(|service| service.name == "displayd")
    );
    assert!(
        validated
            .manifest
            .services
            .iter()
            .any(|service| service.name == "timesyncd")
    );
    let logd = validated
        .manifest
        .services
        .iter()
        .find(|service| service.name == "logd")
        .expect("logd service present");
    assert_eq!(logd.stdio.stdout, Some(initd_config::OutputValue::Null));
    assert_eq!(logd.stdio.stderr, Some(initd_config::OutputValue::Null));
    let sshd = validated
        .manifest
        .services
        .iter()
        .find(|service| service.name == "sshd")
        .expect("sshd service present");
    assert_eq!(sshd.stdio.stdout, Some(initd_config::OutputValue::Logd));
    assert_eq!(sshd.stdio.stderr, Some(initd_config::OutputValue::Logd));
    assert!(
        validated
            .manifest
            .services
            .iter()
            .find(|service| service.name == "pcied")
            .unwrap()
            .allow_process_spawn
    );
    let mut changed_source = source.as_bytes().to_vec();
    changed_source.push(b' ');
    assert_ne!(sha256(source.as_bytes()), sha256(&changed_source));
}

#[test]
fn missing_and_duplicate_early_roles_are_rejected_before_provider_validation() {
    let mut missing = Manifest::parse(initd_config::PRODUCTION_MANIFEST).unwrap();
    missing
        .services
        .retain(|service| service.image.module.as_deref() != Some("platformd"));
    let error = missing.validate(&SystemProtocolCatalog).unwrap_err();
    assert_eq!(error.field, "services");
    assert!(
        error
            .message
            .contains("expected one early platformd module, found 0")
    );

    let mut duplicate = Manifest::parse(initd_config::PRODUCTION_MANIFEST).unwrap();
    let platformd = duplicate.services[0].clone();
    duplicate.services.push(platformd);
    let error = duplicate.validate(&SystemProtocolCatalog).unwrap_err();
    assert_eq!(error.field, "services");
    assert!(
        error
            .message
            .contains("expected one early platformd module, found 2")
    );
}

#[test]
fn early_image_admission_is_fixed_but_grants_follow_the_manifest() {
    let source = production().replace(
        "image = { module = \"platformd\" }",
        "image = { module = \"firmwared\" }",
    );
    assert_error(
        &source,
        "services[0].image.module",
        "unknown early module role",
    );

    let source = production()
        .replace(
            "  { uri = \"naos://service/fs/vfs/managed-launch\", protocol = \"ManagedServiceLauncher\", kind = \"listener\", phase = \"system\" },",
            "  { uri = \"naos://service/fs/vfs/managed-launch\", protocol = \"ManagedServiceLauncher\", kind = \"listener\", phase = \"system\" },\n  { uri = \"naos://kernel/hw/private-secret\", protocol = \"FirmwareRoot\", kind = \"resource\", phase = \"early\" },",
        )
        .replace(
            "  \"naos://kernel/hw/acpi-resource-authority\",\n]",
            "  \"naos://kernel/hw/acpi-resource-authority\",\n  \"naos://kernel/hw/private-secret\",\n]",
        )
        .replace(
            "observe = [\n",
            "observe = [\n  { uri = \"naos://kernel/hw/private-secret\", protocol = \"FirmwareRoot\" },\n",
        );
    validate(&source).unwrap_or_else(|error| panic!("{error:?}"));

    let source = production().replace(
        "provides = [\n  { uri = \"naos://system/platform/pci-topology\", protocol = \"PlatformPciTopology\" },\n  { uri = \"naos://system/platform/power/control\", protocol = \"PlatformPowerControl\" },",
        "provides = [\n  { uri = \"naos://system/platform/pci-topology\", protocol = \"PlatformPciTopology\" },\n  { uri = \"naos://system/platform/power/control\", protocol = \"PlatformPowerControl\" },\n  { uri = \"naos://system/platform/custom\", protocol = \"MemoryObject\", kind = \"resource\" },",
    );
    validate(&source).unwrap_or_else(|error| panic!("{error:?}"));
}

#[test]
fn memory_object_publications_must_be_resources() {
    let source = production().replace(
        "provides = [\n  { uri = \"naos://service/fs/ext4\", protocol = \"Directory\" },",
        "provides = [\n  { uri = \"naos://service/fs/ext4\", protocol = \"Directory\" },\n  { uri = \"naos://service/test/image\", protocol = \"MemoryObject\", kind = \"listener\" },",
    );
    assert_error(
        &source,
        "services[2].provides[1].kind",
        "MemoryObject publications must use kind = resource",
    );
}

#[test]
fn service_directory_grant_and_initd_observation_limits_are_validated() {
    let mut manifest = Manifest::parse(initd_config::PRODUCTION_MANIFEST).unwrap();
    let service = manifest
        .services
        .iter_mut()
        .find(|service| service.name == "ttyd")
        .unwrap();
    for index in 0..513 {
        let uri = format!("naos://kernel/grant-{index}");
        manifest.externals.push(initd_config::External {
            uri: uri.clone(),
            protocol: "FirmwareRoot".into(),
            kind: initd_config::PublicationKindValue::Resource,
            phase: initd_config::PhaseValue::Early,
            min_revision: None,
            max_revision: None,
            features: Vec::new(),
        });
        service.namespace.resolve.push(initd_config::Grant {
            uri,
            protocol: "FirmwareRoot".into(),
            rights: Vec::new(),
            meta_rights: Vec::new(),
            min_revision: None,
            max_revision: None,
            features: Vec::new(),
        });
    }
    let error = manifest.validate(&SystemProtocolCatalog).unwrap_err();
    assert_eq!(error.field, "services[3].namespace");
    assert!(error.message.contains("512 entry limit"));

    assert_eq!(initd_config::MAX_INITD_OBSERVED_URIS, 510);
}

#[test]
fn initd_observation_budget_reserves_two_builtin_grants() {
    let mut manifest = Manifest::parse(initd_config::PRODUCTION_MANIFEST).unwrap();
    for service_index in 0..4 {
        let mut requires = Vec::new();
        for dependency_index in 0..128 {
            let uri = format!("naos://kernel/observer-{service_index}-{dependency_index}");
            manifest.externals.push(initd_config::External {
                uri: uri.clone(),
                protocol: "FirmwareRoot".into(),
                kind: initd_config::PublicationKindValue::Resource,
                phase: initd_config::PhaseValue::Early,
                min_revision: None,
                max_revision: None,
                features: Vec::new(),
            });
            requires.push(uri);
        }
        let ready_uri = format!("naos://system/observer-{service_index}");
        manifest.services.push(initd_config::Service {
            name: format!("observer{service_index}"),
            phase: initd_config::PhaseValue::System,
            image: initd_config::Image {
                module: None,
                path: Some("/bin/observer".into()),
            },
            allow_process_spawn: false,
            oom_protect: false,
            args: Vec::new(),
            env: Default::default(),
            requires,
            when_present: Vec::new(),
            provides: vec![initd_config::Publication {
                uri: ready_uri.clone(),
                protocol: "TerminalManager".into(),
                kind: initd_config::PublicationKindValue::Listener,
                min_revision: None,
                max_revision: None,
                features: Vec::new(),
            }],
            ready: initd_config::Ready {
                uris: vec![ready_uri],
                timeout_ms: None,
            },
            restart: Default::default(),
            stop_grace_ms: None,
            stdio: Default::default(),
            root: Default::default(),
            user: None,
            group: None,
            namespace: Default::default(),
        });
    }
    let error = manifest.validate(&SystemProtocolCatalog).unwrap_err();
    assert_eq!(error.field, "services");
    assert!(error.message.contains("two built-in grants"));
}

#[test]
fn process_spawn_authority_is_configured_and_limited_to_early_services() {
    let mut manifest = Manifest::parse(initd_config::PRODUCTION_MANIFEST).unwrap();
    let ttyd = manifest
        .services
        .iter_mut()
        .find(|service| service.name == "ttyd")
        .unwrap();
    ttyd.allow_process_spawn = true;

    let error = manifest.validate(&SystemProtocolCatalog).unwrap_err();
    assert_eq!(error.field, "services[3].allow_process_spawn");
    assert!(error.message.contains("only early services"));
}

#[test]
fn malformed_unknown_and_oversized_manifests_are_rejected_with_locations() {
    let error = Manifest::parse(b"version = [\n").unwrap_err();
    assert_eq!(error.field, "manifest");
    assert!(error.line.is_some());
    assert!(error.column.is_some());

    let source = production().replace("version = 1", "version = 1\nunknown_key = true");
    assert_error(&source, "manifest", "unknown field");

    let oversized = repeated_bytes(b'a', MAX_MANIFEST_BYTES + 1);
    let error = Manifest::parse(&oversized).unwrap_err();
    assert_eq!(error.field, "manifest");
    assert!(error.message.contains("64 KiB input limit"));
}

fn repeated_bytes(byte: u8, length: usize) -> Vec<u8> {
    vec![byte; length]
}

#[test]
fn early_services_cannot_depend_on_system_phase_externals() {
    let source = production().replace(
        "uri = \"naos://kernel/firmware/root\", protocol = \"FirmwareRoot\", kind = \"resource\", phase = \"early\"",
        "uri = \"naos://kernel/firmware/root\", protocol = \"FirmwareRoot\", kind = \"resource\", phase = \"system\"",
    );
    assert_error(
        &source,
        "services[0].requires",
        "cannot require a system-phase external",
    );
}

#[test]
fn optional_gates_must_name_declared_externals_and_dependency_cycles_fail() {
    let source = production().replace(
        "when_present = [\"naos://service/framebuffer\"]",
        "when_present = [\"naos://system/missing-frontend\"]",
    );
    assert_error(
        &source,
        "services[5].when_present",
        "optional conditions must name a declared provider",
    );

    let source = production().replace(
        "requires = [\"naos://service/terminal/driver\"]",
        "requires = [\"naos://service/terminal/driver\", \"naos://system/console\"]",
    );
    assert_error(
        &source,
        "services.requires",
        "dependency graph contains a cycle",
    );
}

#[test]
fn hook_grant_must_match_shared_grant_revision_range() {
    let source = production().replace(
        "{ uri = \"naos://system/console\", protocol = \"ConsoleFrontend\", rights = [\"invoke\"] },",
        "{ uri = \"naos://system/terminal\", protocol = \"TerminalManager\", rights = [\"invoke\"], min_revision = 1, max_revision = 2 },",
    );
    assert_error(
        &source,
        "session.hook_namespace.connect[0]",
        "must use the same revision range",
    );
}

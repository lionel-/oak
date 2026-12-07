//! Help for workspace packages over stdio, rendered by a real R from the saved
//! Rd files of the package.
//!
//! Each workspace render runs from its package root. [`Workspace`]'s R
//! wrapper recognizes it by the `tools::loadPkgRdMacros()` call in the script,
//! counts it under the basename of the package root and holds it while a gate
//! is closed for that label. Once released, it copies the staged package and
//! topic that R is about to render.

use super::*;

const LIBRARY_WAIT: Duration = Duration::from_secs(30);

/// A saved topic that is found, rendered with the local macro, and replaced
/// after `devtools::document()` rewrites it. Lookup follows the indexed
/// aliases through same-size renames, takes the last duplicate, falls back to
/// `<topic>.Rd`, skips only an alias that isn't UTF-8 while R still renders
/// the raw latin1 bytes, and never uses the same-name installed copy.
#[test]
fn test_stdio_workspace_help_follows_saved_rd() {
    let workspace = Workspace::new();
    let installed = workspace.source("devpkg", "0.1.0", "", "export(dev_fun, dev_undoc)\n", &[
        (
            "dev_fun.Rd",
            rd("dev_fun", &["dev_fun"], "Installed copy", "Installed x."),
        ),
        (
            "dev_undoc.Rd",
            rd(
                "dev_undoc",
                &["dev_undoc"],
                "Installed undoc",
                "Installed x.",
            ),
        ),
    ]);
    install_package(&workspace.r, &workspace.library(), &installed);

    let mut cafe =
        b"\\name{cafe}\n\\alias{caf\xe9}\n\\alias{dev_cafe}\n\\encoding{latin1}\n".to_vec();
    cafe.extend_from_slice(b"\\title{Caf\xe9 page}\n\\description{Latin1.}\n");
    // The checkout's basename differs from the package name.
    let package = workspace.package("devpkg-checkout", "devpkg", "", DEV_NAMESPACE, &[
        (
            "dev_fun.Rd",
            rd("dev_fun", &["dev_fun"], "Dev page one", "Arg x.").into(),
        ),
        (
            "helpers.Rd",
            rd("helpers", &["dev_aaa"], "Helpers page", "Arg x.").into(),
        ),
        (
            "dup_a.Rd",
            rd("dup_a", &["dev_dup"], "Dup page A", "Arg x.").into(),
        ),
        (
            "dup_b.Rd",
            rd("dup_b", &["dev_dup"], "Dup page B", "Arg x.").into(),
        ),
        (
            "dev_plain.Rd",
            rd("plain", &["plain"], "Plain page", "Arg x.").into(),
        ),
        ("cafe.Rd", cafe),
        ("macros/local.Rd", LOCAL_MACRO_ONE.into()),
    ]);
    let uri = workspace.document(&package, DEV_SCRIPT);

    let mut server = workspace.start();
    initialize_workspace(&mut server, &[&package]);
    wait_for_watcher(&mut server, |watcher| {
        watcher["globPattern"] == "**/man/*.[Rr][Dd]"
    });
    open_help(&mut server, &uri, DEV_SCRIPT);
    wait_for_libraries(&mut server, &uri, 7);

    let page = hover(&mut server, &uri, 0);
    assert_help(&page, "Dev page one");
    assert_help(&page, "Described with local-one.");
    assert_help(&page, "devpkg version 1.0.0");
    assert!(!page.to_string().contains("Installed"));
    assert_eq!(
        hover(&mut server, &uri, 1)["value"],
        "``` r\ndev_undoc(x)\n```\n"
    );
    assert_help(&hover(&mut server, &uri, 2), "Plain page");
    assert_help(&hover(&mut server, &uri, 3), "Dup page B");
    assert_help(&hover(&mut server, &uri, 4), "Caf\u{e9} page");
    assert_help(&hover(&mut server, &uri, 5), "Helpers page");

    let man = package.join("man");
    save(
        &man.join("dev_fun.Rd"),
        rd("dev_fun", &["dev_fun"], "Dev page two", "Arg x."),
    );
    // The rename keeps the file's size.
    save(
        &man.join("helpers.Rd"),
        rd("helpers", &["dev_bbb"], "Helpers page", "Arg x."),
    );
    notify(&mut server, &[
        (&man.join("dev_fun.Rd"), 2),
        (&man.join("helpers.Rd"), 2),
    ]);
    sync(&mut server, &uri);

    assert_help(&hover(&mut server, &uri, 0), "Dev page two");
    assert_help(&hover(&mut server, &uri, 6), "Helpers page");
    assert_eq!(
        hover(&mut server, &uri, 5)["value"],
        "``` r\ndev_aaa(x)\n```\n"
    );
    stop_help(server);
}

/// Re-exports search the defining package first and fall through workspace
/// candidates without the topic.
#[test]
fn test_stdio_workspace_help_reexport_candidates() {
    let workspace = Workspace::new();
    install_help_package(
        &workspace.r,
        &workspace.library(),
        "inst",
        "fixpkg",
        "1.0.0",
    );
    let donor = workspace.package(
        "wsdonor",
        "wsdonor",
        "",
        "export(donor_fun, donor_documented)\n",
        &[(
            "donor_documented.Rd",
            rd(
                "donor_documented",
                &["donor_documented"],
                "Donor page",
                "Arg x.",
            )
            .into(),
        )],
    );
    std::fs::write(
        donor.join("R/code.R"),
        "donor_fun <- function(x) x\ndonor_documented <- function(x) x\n",
    )
    .unwrap();
    let package = workspace.package(
        "devpkg",
        "devpkg",
        "Imports: fixpkg, wsdonor\n",
        "export(fixture_fun, donor_fun, donor_documented)\n\
         importFrom(fixpkg, fixture_fun)\n\
         importFrom(wsdonor, donor_fun, donor_documented)\n",
        &[("reexports.Rd", REEXPORTS.into())],
    );
    let text = "devpkg::fixture_fun(1)\ndevpkg::donor_fun(1)\ndevpkg::donor_documented(1)\ntools::Rd2HTML\n";
    let uri = workspace.document(&package, text);

    let mut server = workspace.start();
    initialize_workspace(&mut server, &[&package, &donor]);
    open_help(&mut server, &uri, text);
    wait_for_libraries(&mut server, &uri, 3);

    let position = |line| at(&uri, line, 10);
    let installed = server.request("textDocument/hover", position(0));
    assert_help(&installed["contents"], "inst: fixture_fun");
    let fallthrough = server.request("textDocument/hover", position(1));
    assert_help(
        &fallthrough["contents"],
        "Objects exported from other packages",
    );
    let donor_page = server.request("textDocument/hover", position(2));
    assert_help(&donor_page["contents"], "Donor page");
    stop_help(server);
}

/// A save processed while a render is in flight keeps the older result out
/// of the current request, for the topic, a local macro and `DESCRIPTION`.
/// R renders the staged inputs from before the save, not the saved files.
#[test]
fn test_stdio_workspace_help_gated_save() {
    let workspace = Workspace::new();
    let package = workspace.package("devpkg", "devpkg", "", DEV_NAMESPACE, &[
        (
            "dev_fun.Rd",
            rd("dev_fun", &["dev_fun"], "Version one", "Arg x.").into(),
        ),
        (
            "dev_probe.Rd",
            rd("dev_probe", &["dev_probe"], "Probe page", "Probe x.").into(),
        ),
        ("macros/local.Rd", LOCAL_MACRO_ONE.into()),
    ]);
    let text = "dev_fun(1, 2)\ndev_probe(1, 2)\ntools::Rd2HTML\n";
    let uri = workspace.document(&package, text);
    let topic = package.join("man/dev_fun.Rd");
    let fallback = "``` r\ndev_fun(x, y)\n```\n";

    let mut server = workspace.start();
    initialize_workspace(&mut server, &[&package]);
    open_help(&mut server, &uri, text);
    wait_for_libraries(&mut server, &uri, 2);
    // The probe's key covers the local macros and `DESCRIPTION` but not
    // `dev_fun`'s topic. Its warm parameter docs disappear once an update to
    // either is processed.
    let probe = (1, 10);
    assert_help(&hover(&mut server, &uri, 1), "Probe page");
    wait_for_parameter_doc(&mut server, &uri, probe, Some("Probe x."));

    workspace.gate("devpkg");
    let first = server.send_request("textDocument/hover", at(&uri, 0, 2));
    workspace.wait_for_starts(&mut server, "devpkg", 2);
    save(&topic, rd("dev_fun", &["dev_fun"], "Version two", "Arg x."));
    notify(&mut server, &[(&topic, 2)]);
    sync(&mut server, &uri);
    workspace.release("devpkg");
    let reply = server.response(first, R_WAIT);
    assert_eq!(reply["result"]["contents"]["value"], fallback);
    let staged = workspace.staged("devpkg", 2);
    assert!(read(&staged.join("man/dev_fun.Rd")).contains("Version one"));
    assert!(read(&staged.join("man/macros/local.Rd")).contains("local-one"));
    assert!(read(&staged.join("DESCRIPTION")).contains("Package: devpkg"));
    assert!(read(&workspace.staged_topic("devpkg", 2)).contains("Version one"));
    let page = hover(&mut server, &uri, 0);
    assert_help(&page, "Version two");
    assert_help(&page, "local-one");

    // A local macro saved during the render.
    let starts = workspace.starts("devpkg");
    workspace.hold("devpkg");
    save(
        &topic,
        rd("dev_fun", &["dev_fun"], "Version three", "Arg x."),
    );
    notify(&mut server, &[(&topic, 2)]);
    sync(&mut server, &uri);
    let second = server.send_request("textDocument/hover", at(&uri, 0, 2));
    workspace.wait_for_starts(&mut server, "devpkg", starts + 1);
    let local = package.join("man/macros/local.Rd");
    save(&local, "\\newcommand{\\localmacro}{local-two}\n");
    notify(&mut server, &[(&local, 2)]);
    wait_for_parameter_doc(&mut server, &uri, probe, None);
    workspace.release("devpkg");
    let reply = server.response(second, R_WAIT);
    assert_eq!(reply["result"]["contents"]["value"], fallback);
    let staged = workspace.staged("devpkg", starts + 1);
    assert!(read(&staged.join("man/macros/local.Rd")).contains("local-one"));
    let page = hover(&mut server, &uri, 0);
    assert_help(&page, "Version three");
    assert_help(&page, "local-two");

    // `DESCRIPTION` saved during the render.
    wait_for_parameter_doc(&mut server, &uri, probe, Some("Probe x."));
    workspace.hold("devpkg");
    save(
        &topic,
        rd("dev_fun", &["dev_fun"], "Version four", "Arg x."),
    );
    notify(&mut server, &[(&topic, 2)]);
    sync(&mut server, &uri);
    let starts = workspace.starts("devpkg");
    let third = server.send_request("textDocument/hover", at(&uri, 0, 2));
    workspace.wait_for_starts(&mut server, "devpkg", starts + 1);
    let description = package.join("DESCRIPTION");
    let bumped = std::fs::read_to_string(&description)
        .unwrap()
        .replace("Version: 1.0.0", "Version: 1.0.1");
    save(&description, bumped);
    notify(&mut server, &[(&description, 2)]);
    wait_for_parameter_doc(&mut server, &uri, probe, None);
    workspace.release("devpkg");
    let reply = server.response(third, R_WAIT);
    assert_eq!(reply["result"]["contents"]["value"], fallback);
    let staged = workspace.staged("devpkg", starts + 1);
    assert!(read(&staged.join("DESCRIPTION")).contains("Version: 1.0.0"));
    let page = hover(&mut server, &uri, 0);
    assert_help(&page, "Version four");
    assert_help(&page, "devpkg version 1.0.1");
    stop_help(server);
}

/// Signature help returns formals while R renders, then attaches parameter
/// docs only from the entry for the current key. Warm hover and completion
/// resolve answer while both render slots are occupied.
#[test]
fn test_stdio_workspace_signature_help_and_warm_requests() {
    let workspace = Workspace::new();
    let package = workspace.package("devpkg", "devpkg", "", DEV_NAMESPACE, &[
        (
            "dev_fun.Rd",
            rd("dev_fun", &["dev_fun"], "Dev page", "Arg x one.").into(),
        ),
        (
            "dev_other.Rd",
            rd("dev_other", &["dev_other"], "Other page", "Arg x.").into(),
        ),
    ]);
    let text = "dev_fun(1, 2)\ndevpkg::dev_other\ntools::Rd2HTML\n";
    let uri = workspace.document(&package, text);
    let busy = ["busya", "busyb"].map(|label| {
        let package = workspace.package(label, label, "", "export(busy_fun)\n", &[(
            "busy_fun.Rd",
            rd(
                "busy_fun",
                &["busy_fun"],
                &format!("Busy page {label}"),
                "Arg x.",
            )
            .into(),
        )]);
        std::fs::write(package.join("R/code.R"), "busy_fun <- function(x, y) x\n").unwrap();
        let text = "busy_fun(1, 2)\ntools::Rd2HTML\n";
        let uri = workspace.document(&package, text);
        (package, uri, text)
    });
    let topic = package.join("man/dev_fun.Rd");

    let mut server = workspace.start();
    initialize_workspace(&mut server, &[&package, &busy[0].0, &busy[1].0]);
    open_help(&mut server, &uri, text);
    wait_for_libraries(&mut server, &uri, 2);

    workspace.gate("devpkg");
    let signature = server.send_request("textDocument/signatureHelp", at(&uri, 0, 8));
    let signature = server.response(signature, Duration::from_secs(2));
    let information = &signature["result"]["signatures"][0];
    assert_eq!(information["label"], "dev_fun(x, y)");
    assert_eq!(information["parameters"][0].get("documentation"), None);
    workspace.wait_for_starts(&mut server, "devpkg", 1);
    workspace.release("devpkg");
    wait_for_parameter_doc(&mut server, &uri, (0, 8), Some("Arg x one."));

    let item = wait_for_completion_item(&mut server, &uri, (1, 8), "dev_other");
    let resolved = server.request("completionItem/resolve", item.clone());
    assert_help(&resolved["documentation"], "Other page");

    save(
        &topic,
        rd("dev_fun", &["dev_fun"], "Dev page", "Arg x two."),
    );
    notify(&mut server, &[(&topic, 2)]);
    sync(&mut server, &uri);
    assert_eq!(parameter_doc(&mut server, &uri, (0, 8)), Value::Null);
    wait_for_parameter_doc(&mut server, &uri, (0, 8), Some("Arg x two."));

    for (package, uri, text) in &busy {
        let label = package.file_name().unwrap().to_str().unwrap();
        open_help(&mut server, uri, text);
        wait_for_libraries(&mut server, uri, 1);
        workspace.gate(label);
    }
    let busy_hovers = busy.each_ref().map(|(package, uri, _)| {
        let id = server.send_request("textDocument/hover", at(uri, 0, 2));
        let label = package.file_name().unwrap().to_str().unwrap();
        workspace.wait_for_starts(&mut server, label, 1);
        (label, id)
    });
    let warm = server.send_request("textDocument/hover", at(&uri, 0, 2));
    let warm = server.response(warm, Duration::from_secs(2));
    assert_help(&warm["result"]["contents"], "Arg x two.");
    let resolve = server.send_request("completionItem/resolve", item);
    let resolve = server.response(resolve, Duration::from_secs(2));
    assert_help(&resolve["result"]["documentation"], "Other page");
    assert!(!server.inbox.iter().any(|message| {
        message.get("method").is_none() && busy_hovers.iter().any(|(_, id)| message["id"] == *id)
    }));

    for (label, id) in busy_hovers {
        workspace.release(label);
        let reply = server.response(id, R_WAIT);
        assert_help(&reply["result"]["contents"], &format!("Busy page {label}"));
    }
    stop_help(server);
}

/// Library watcher updates, registered as relative patterns, reach the
/// render key of an installed `RdMacros` dependency when it becomes available
/// and when a same-version reinstall changes its `Built` field, for the
/// dependency and for the package it names in `RdMacros`. Both keep a latin1
/// `Title` and `Author` in their installed `DESCRIPTION`, which isn't UTF-8.
/// R and the key use the installed copy, not the same-name workspace package.
#[test]
fn test_stdio_workspace_help_macro_dependency_watcher() {
    let workspace = Workspace::new();
    let shadow = workspace.package("macrodep", "macrodep", "", "", &[(
        "macros/dep.Rd",
        "\\newcommand{\\depmacro}{workspace-macro}\n".into(),
    )]);
    let package = workspace.package(
        "devpkg",
        "devpkg",
        "RdMacros: macrodep\n",
        DEV_NAMESPACE,
        &[(
            "dev_fun.Rd",
            rd_with(
                "dev_fun",
                &["dev_fun"],
                "Dev page",
                "Arg x.",
                "Uses \\depmacro{} and \\transmacro{}.",
            ),
        )],
    );
    let text = "dev_fun(1, 2)\ntools::Rd2HTML\n";
    let uri = workspace.document(&package, text);
    let install = |name: &str, rd_macros: &str, macro_name: &str, text: &str| {
        let source = workspace.source(name, "1.0.0", rd_macros, "", &[(
            "macros/dep.Rd",
            format!("\\newcommand{{\\{macro_name}}}{{{text}}}\n"),
        )]);
        latin1_description(&source.join("DESCRIPTION"));
        install_package(&workspace.r, &workspace.library(), &source);
        let installed = workspace.library().join(name).join("DESCRIPTION");
        assert!(std::str::from_utf8(&std::fs::read(installed).unwrap()).is_err());
    };
    install("macrotrans", "", "transmacro", "trans-macro-one");

    let mut server = workspace.start();
    initialize_workspace(&mut server, &[&package, &shadow]);
    open_help(&mut server, &uri, text);
    wait_for_libraries(&mut server, &uri, 1);
    let library = url::Url::from_file_path(workspace.library())
        .unwrap()
        .to_string();
    let registration = wait_for_watcher(&mut server, |watcher| {
        watcher["globPattern"]["pattern"] == "*" &&
            watcher["globPattern"]["baseUri"]
                .as_str()
                .is_some_and(|base| base.trim_end_matches('/') == library)
    });
    assert_eq!(registration["method"], "client/registerCapability");
    let entry = format!("{library}/macrodep");
    let transitive = format!("{library}/macrotrans");

    let missing = hover(&mut server, &uri, 0);
    assert_help(&missing, "Dev page");
    assert!(!missing.to_string().contains("dep-macro"));
    assert!(!missing.to_string().contains("workspace-macro"));

    let rd_macros = "RdMacros: macrotrans\n";
    install("macrodep", rd_macros, "depmacro", "dep-macro-one");
    notify_uris(&mut server, &[(&entry, 1)]);
    let page = wait_for_hover(&mut server, &uri, (0, 2), "dep-macro-one");
    assert_help(&page, "trans-macro-one");

    // `Built` records the installation time in seconds.
    thread::sleep(Duration::from_millis(1100));
    install("macrodep", rd_macros, "depmacro", "dep-macro-two");
    notify_uris(&mut server, &[(&entry, 3), (&entry, 1)]);
    let page = wait_for_hover(&mut server, &uri, (0, 2), "dep-macro-two");
    assert!(!page.to_string().contains("workspace-macro"));

    thread::sleep(Duration::from_millis(1100));
    install("macrotrans", "", "transmacro", "trans-macro-two");
    notify_uris(&mut server, &[(&transitive, 3), (&transitive, 1)]);
    let page = wait_for_hover(&mut server, &uri, (0, 2), "trans-macro-two");
    assert_help(&page, "dep-macro-two");
    stop_help(server);
}

/// Two workspace checkouts of one package, which is also installed. Bare calls
/// in the second checkout's own code are documented by that checkout, for a
/// hover deferred behind a render and for signature help queued behind one.
/// `samepkg::same_fun` follows environment precedence to the first checkout,
/// for hover and completion resolve, and no request uses the installed copy.
#[test]
fn test_stdio_workspace_help_second_checkout() {
    let workspace = Workspace::new();
    let installed = workspace.source("samepkg", "0.1.0", "", SAME_NAMESPACE, &[(
        "same_fun.Rd",
        rd("same_fun", &["same_fun"], "Installed page", "Installed x."),
    )]);
    std::fs::write(installed.join("R/code.R"), SAME_CODE).unwrap();
    install_package(&workspace.r, &workspace.library(), &installed);
    let [first, second] = ["a", "b"].map(|checkout| {
        let label = checkout.to_uppercase();
        let package = workspace.package(
            &format!("samepkg-{checkout}"),
            "samepkg",
            "",
            SAME_NAMESPACE,
            &[
                (
                    "same_fun.Rd",
                    rd(
                        "same_fun",
                        &["same_fun"],
                        &format!("Checkout {label} page"),
                        &format!("Arg x {label}."),
                    )
                    .into(),
                ),
                (
                    "same_other.Rd",
                    rd(
                        "same_other",
                        &["same_other"],
                        &format!("Other {label} page"),
                        &format!("Other x {label}."),
                    )
                    .into(),
                ),
            ],
        );
        std::fs::write(package.join("R/code.R"), SAME_CODE).unwrap();
        package
    });
    let text = "same_fun(1, 2)\nsamepkg::same_fun(1, 2)\nsame_other(1, 2)\ntools::Rd2HTML\n";
    let uri = workspace.document(&second, text);

    let mut server = workspace.start();
    initialize_workspace(&mut server, &[&first, &second]);
    open_help(&mut server, &uri, text);
    wait_for_libraries(&mut server, &uri, 3);

    workspace.gate("samepkg-b");
    let deferred = server.send_request("textDocument/hover", at(&uri, 0, 2));
    workspace.wait_for_starts(&mut server, "samepkg-b", 1);
    workspace.release("samepkg-b");
    let reply = server.response(deferred, R_WAIT);
    assert_help(&reply["result"]["contents"], "Checkout B page");
    assert_eq!(
        parameter_doc(&mut server, &uri, (0, 9))["value"]
            .as_str()
            .map(|value| value.contains("Arg x B.")),
        Some(true)
    );

    workspace.hold("samepkg-b");
    let signature = server.request("textDocument/signatureHelp", at(&uri, 2, 11));
    let information = &signature["signatures"][0];
    assert_eq!(information["label"], "same_other(x, y)");
    assert_eq!(information["parameters"][0].get("documentation"), None);
    workspace.wait_for_starts(&mut server, "samepkg-b", 2);
    workspace.release("samepkg-b");
    wait_for_parameter_doc(&mut server, &uri, (2, 11), Some("Other x B."));

    let qualified = wait_for_hover(&mut server, &uri, (1, 10), "Checkout A page");
    assert!(!qualified.to_string().contains("Installed"));
    let item = wait_for_completion_item(&mut server, &uri, (1, 10), "same_fun");
    let resolved = server.request("completionItem/resolve", item);
    assert_help(&resolved["documentation"], "Checkout A page");
    assert_eq!(workspace.starts("samepkg-a"), 1);
    stop_help(server);
}

/// A reply deferred behind a render keeps the page only while following the
/// item's route again leads to the same donor. After the re-exporting
/// package's `NAMESPACE` switches donors, with both still live, the reply
/// deferred behind the old donor's render stays undocumented. Resolving the
/// item again finds it anew in the unchanged document and gets the new
/// donor's page, as a fresh hover does.
#[test]
fn test_stdio_workspace_help_reexport_route_change() {
    let workspace = Workspace::new();
    let donors = ["donora", "donorb"].map(|name| {
        let page = format!("Donor {name} page");
        let package = workspace.package(name, name, "", "export(foo)\n", &[(
            "foo.Rd",
            rd("foo", &["foo"], &page, "Arg x.").into(),
        )]);
        std::fs::write(package.join("R/code.R"), "foo <- function(x, y) x\n").unwrap();
        package
    });
    let outer = workspace.package(
        "outerpkg",
        "outerpkg",
        "Imports: donora, donorb\n",
        "importFrom(donora, foo)\nexport(foo)\n",
        &[],
    );
    let text = "outerpkg::foo(1, 2)\nouterpkg::f\ntools::Rd2HTML\n";
    let uri = workspace.document(&outer, text);
    let namespace = outer.join("NAMESPACE");

    let mut server = workspace.start();
    initialize_workspace(&mut server, &[&outer, &donors[0], &donors[1]]);
    open_help(&mut server, &uri, text);
    wait_for_libraries(&mut server, &uri, 2);

    let item = wait_for_completion_item(&mut server, &uri, (1, 11), "foo");
    workspace.gate("donora");
    // Within `R_WAIT` of sending, shorter than the waiter's timeout, the
    // reply can only come from the render finishing.
    let deadline = Instant::now() + R_WAIT;
    let deferred = server.send_request("completionItem/resolve", item.clone());
    workspace.wait_for_starts(&mut server, "donora", 1);
    save(&namespace, "importFrom(donorb, foo)\nexport(foo)\n");
    // Workspace `NAMESPACE` files aren't watched. A `DESCRIPTION` event
    // rescans the package, which reads the new `NAMESPACE` revision.
    notify(&mut server, &[(&outer.join("DESCRIPTION"), 2)]);
    // A hover before the rescan lands would wait on `donora`'s gated render.
    // Go-to-definition doesn't wait on renders.
    wait_for_definition(&mut server, &uri, (0, 10), "donorb");
    wait_for_hover(&mut server, &uri, (0, 10), "Donor donorb page");
    workspace.release("donora");
    let reply = server.response(deferred, deadline.saturating_duration_since(Instant::now()));
    assert_eq!(reply["result"]["label"], "foo");
    assert_eq!(reply["result"].get("documentation"), None);

    let resolved = server.request("completionItem/resolve", item);
    assert_help(&resolved["documentation"], "Donor donorb page");
    assert_eq!(workspace.starts("donora"), 1);
    stop_help(server);
}

/// A re-export's donor comes from the re-exporting package's environment,
/// not the document's. `outerpkg` imports `donor` from library A, where it
/// has no topic for `foo`. A nested document's environment selects another
/// `donor` build, from library B. Completion resolve in that document uses
/// `outerpkg`'s workspace page like hover, in a reply deferred behind the
/// render and once the page is cached, also after a save. Once the donor in
/// library A is replaced while a reply waits, that reply stays undocumented,
/// even with the new donor's page cached. Resolving the item again finds it
/// anew in the unchanged document and gets that page.
#[test]
fn test_stdio_workspace_help_reexport_donor_from_importer_environment() {
    let workspace = Workspace::new();
    let library_b = workspace.root.join("library-b");
    let staging = workspace.root.join("library-staging");
    std::fs::create_dir(&library_b).unwrap();
    std::fs::create_dir(&staging).unwrap();
    let rd_topic = |name: &str, title: &str| {
        let rd = rd_with(name, &[name], title, "Arg x.", "Described.");
        (format!("{name}.Rd"), String::from_utf8(rd).unwrap())
    };
    let install = |library: &Path, version: &str, exports: &[&str], titles: &[(&str, &str)]| {
        let topics: Vec<_> = titles
            .iter()
            .map(|(name, title)| rd_topic(name, title))
            .collect();
        let topics: Vec<_> = topics
            .iter()
            .map(|(file, text)| (file.as_str(), text.clone()))
            .collect();
        let namespace = format!("export({})\n", exports.join(", "));
        let source = workspace.source("donor", version, "", &namespace, &topics);
        let code: String = exports
            .iter()
            .map(|name| format!("{name} <- function(x, y) x\n"))
            .collect();
        std::fs::write(source.join("R/code.R"), code).unwrap();
        install_package(&workspace.r, library, &source);
    };
    let other = ("donor_other", "Donor other page");
    install(&workspace.library(), "1.0.0", &["foo", "donor_other"], &[
        other,
    ]);
    install(&library_b, "2.0.0", &["foo", "donor_other"], &[
        ("foo", "Donor B page"),
        other,
    ]);
    install(&staging, "1.1.0", &["foo", "donor_other", "donor_new"], &[
        ("foo", "Donor A two page"),
        other,
    ]);

    let reexports = |title: &str| {
        format!(
            "\\docType{{import}}\n\\name{{reexports}}\n\\alias{{reexports}}\n\\alias{{foo}}\n\
             \\title{{{title}}}\n\\description{{\nImported.\n}}\n"
        )
    };
    let outer = workspace.package(
        "outerpkg",
        "outerpkg",
        "Imports: donor\n",
        "importFrom(donor, foo)\nexport(foo)\n",
        &[("reexports.Rd", reexports("Reexports one").into())],
    );
    let outer_text = "donor::d\ntools::Rd2HTML\n";
    let outer_uri = workspace.document(&outer, outer_text);
    let nested = outer.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(
        nested.join(".Rprofile"),
        format!(".libPaths(c(\"{}\", .libPaths()))\n", library_b.display()),
    )
    .unwrap();
    let text = "outerpkg::foo(1, 2)\nouterpkg::f\ntools::Rd2HTML\n";
    std::fs::write(nested.join("use.R"), text).unwrap();
    let uri = url::Url::from_file_path(nested.join("use.R"))
        .unwrap()
        .to_string();

    let mut server = workspace.start();
    initialize_workspace(&mut server, &[&outer]);
    open_help(&mut server, &outer_uri, outer_text);
    open_help(&mut server, &uri, text);
    wait_for_libraries(&mut server, &outer_uri, 1);
    wait_for_libraries(&mut server, &uri, 2);

    // Unchanged route.
    let item = wait_for_completion_item(&mut server, &uri, (1, 11), "foo");
    assert!(item["data"]["Oak"].is_object());
    workspace.gate("outerpkg");
    let deferred = server.send_request("completionItem/resolve", item.clone());
    workspace.wait_for_starts(&mut server, "outerpkg", 1);
    workspace.release("outerpkg");
    let reply = server.response(deferred, R_WAIT);
    assert_help(&reply["result"]["documentation"], "Reexports one");
    let resolved = server.request("completionItem/resolve", item.clone());
    assert_help(&resolved["documentation"], "Reexports one");
    let page = server.request("textDocument/hover", at(&uri, 0, 10))["contents"].clone();
    assert_help(&page, "Reexports one");

    // The donor build changes while a reply waits on a render.
    let topic = outer.join("man/reexports.Rd");
    save(&topic, reexports("Reexports two"));
    notify(&mut server, &[(&topic, 2)]);
    sync(&mut server, &uri);
    workspace.hold("outerpkg");
    // Within `R_WAIT` of sending, shorter than the waiter's timeout, the
    // reply can only come from the render finishing.
    let deadline = Instant::now() + R_WAIT;
    let deferred = server.send_request("completionItem/resolve", item.clone());
    workspace.wait_for_starts(&mut server, "outerpkg", 2);
    let installed = workspace.library().join("donor");
    std::fs::rename(&installed, workspace.root.join("donor-old")).unwrap();
    std::fs::rename(staging.join("donor"), &installed).unwrap();
    let entry = url::Url::from_file_path(&installed).unwrap().to_string();
    notify_uris(&mut server, &[(&entry, 3), (&entry, 1)]);
    wait_for_completion_item(&mut server, &outer_uri, (0, 8), "donor_new");
    // The new donor's page is cached, so only the stale route keeps it out.
    let page = wait_for_hover(&mut server, &uri, (0, 10), "Donor A two page");
    assert!(!page.to_string().contains("Donor B page"));
    workspace.release("outerpkg");
    let reply = server.response(deferred, deadline.saturating_duration_since(Instant::now()));
    assert_eq!(reply["result"]["label"], "foo");
    assert_eq!(reply["result"].get("documentation"), None);
    let resolved = server.request("completionItem/resolve", item);
    assert_help(&resolved["documentation"], "Donor A two page");
    assert_eq!(workspace.starts("outerpkg"), 2);
    stop_help(server);
}

/// Rewrite the `Title`, `Author` and `Encoding` that [`write_package()`]
/// gives a source `DESCRIPTION` as latin1, which isn't UTF-8.
fn latin1_description(path: &Path) {
    let text = read(path)
        .replace("Title: Fixture\n", "Title: Caf\u{e9}\n")
        .replace("Author: Oak\n", "Author: Jos\u{e9}\n")
        .replace("Encoding: UTF-8\n", "Encoding: latin1\n");
    let bytes: Vec<u8> = text.chars().map(|character| character as u8).collect();
    assert!(std::str::from_utf8(&bytes).is_err());
    std::fs::write(path, bytes).unwrap();
}

const DEV_NAMESPACE: &str = "export(dev_fun, dev_undoc, dev_plain, dev_dup, dev_cafe, dev_aaa, dev_bbb, dev_other, dev_probe)\n";

const DEV_CODE: &str = "dev_fun <- function(x, y) x\n\
    dev_undoc <- function(x) x\n\
    dev_plain <- function(x) x\n\
    dev_dup <- function(x) x\n\
    dev_cafe <- function(x) x\n\
    dev_aaa <- function(x) x\n\
    dev_bbb <- function(x) x\n\
    dev_other <- function(x) x\n\
    dev_probe <- function(x, y) x\n";

const DEV_SCRIPT: &str = "dev_fun(1, 2)\ndev_undoc(1)\ndev_plain(1)\ndev_dup(1)\ndev_cafe(1)\ndev_aaa(1)\ndev_bbb(1)\ntools::Rd2HTML\n";

const SAME_NAMESPACE: &str = "export(same_fun, same_other)\n";

const SAME_CODE: &str = "same_fun <- function(x, y) x\nsame_other <- function(x, y) x\n";

const LOCAL_MACRO_ONE: &str = "\\newcommand{\\localmacro}{local-one}\n";

const REEXPORTS: &str = "% Generated by roxygen2: do not edit by hand
\\docType{import}
\\name{reexports}
\\alias{reexports}
\\alias{fixture_fun}
\\alias{donor_fun}
\\alias{donor_documented}
\\title{Objects exported from other packages}
\\keyword{internal}
\\description{
These objects are imported from other packages.
}
";

/// A topic as `devtools::document()` writes it. `\details{}` comes last, so
/// the hover keeps the page footer with the package name and version.
fn rd(name: &str, aliases: &[&str], title: &str, x_doc: &str) -> String {
    let description = "Described with \\localmacro{}.";
    String::from_utf8(rd_with(name, aliases, title, x_doc, description)).unwrap()
}

fn rd_with(name: &str, aliases: &[&str], title: &str, x_doc: &str, description: &str) -> Vec<u8> {
    let aliases: String = aliases
        .iter()
        .map(|alias| format!("\\alias{{{alias}}}\n"))
        .collect();
    format!(
        "% Generated by roxygen2: do not edit by hand\n\
         % Please edit documentation in R/code.R\n\
         \\name{{{name}}}\n{aliases}\\title{{{title}}}\n\
         \\usage{{\n{name}(x, y)\n}}\n\
         \\arguments{{\n\\item{{x}}{{{x_doc}}}\n\n\\item{{y}}{{Arg y.}}\n}}\n\
         \\description{{\n{description}\n}}\n\
         \\details{{\nDetails.\n}}\n"
    )
    .into_bytes()
}

/// Packages under one canonical root, with an R wrapper that counts and gates
/// workspace renders.
struct Workspace {
    _dir: TempDir,
    root: PathBuf,
    r: PathBuf,
    wrapper: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let r = which::which("R").unwrap();
        let dir = tempfile::tempdir().unwrap();
        // R reports normalized library paths. A canonical root keeps them
        // equal to the paths in the test's watched-file notifications.
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("library")).unwrap();
        std::fs::create_dir(root.join("sources")).unwrap();
        let wrapper = root.join("gated-r");
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
script=
previous=
for arg; do
    [ "$previous" = "-f" ] && script=$arg
    previous=$arg
done
if [ -n "$script" ] && grep -q loadPkgRdMacros "$script" 2>/dev/null; then
    dir=$OAK_TEST_HELP_DIR
    label=$(basename "$(pwd -P)")
    until mkdir "$dir/lock-$label" 2>/dev/null; do sleep 0.01; done
    echo "$*" >> "$dir/starts-$label"
    count=$(wc -l < "$dir/starts-$label" | tr -d ' ')
    rmdir "$dir/lock-$label"
    if [ -f "$dir/gate-$label" ]; then
        elapsed=0
        until [ -f "$dir/release-$label" ] || [ -f "$dir/release-all" ]; do
            [ "$elapsed" -lt 800 ] || exit 3
            elapsed=$((elapsed + 1))
            sleep 0.025
        done
    fi
    for arg; do
        [ -f "$arg/DESCRIPTION" ] && cp -R "$arg" "$dir/staged-$label-$count"
        case "$arg" in
            *.Rd|*.rd) [ -f "$arg" ] && cp "$arg" "$dir/topic-$label-$count.Rd" ;;
        esac
    done
fi
exec "$OAK_TEST_REAL_R" "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            _dir: dir,
            root,
            r,
            wrapper,
        }
    }

    fn library(&self) -> PathBuf {
        self.root.join("library")
    }

    /// Write a package source outside the workspace, for installation.
    fn source(
        &self,
        name: &str,
        version: &str,
        description: &str,
        namespace: &str,
        topics: &[(&str, String)],
    ) -> PathBuf {
        let dir = tempfile::tempdir_in(self.root.join("sources"))
            .unwrap()
            .keep();
        let package = dir.join(name);
        let topics: Vec<_> = topics
            .iter()
            .map(|(file, text)| (*file, text.clone().into_bytes()))
            .collect();
        write_package(&package, name, version, description, namespace, &topics);
        package
    }

    /// A workspace package in `<root>/<folder>` whose `.Rprofile` puts the
    /// test library first.
    fn package(
        &self,
        folder: &str,
        name: &str,
        description: &str,
        namespace: &str,
        topics: &[(&str, Vec<u8>)],
    ) -> PathBuf {
        let package = self.root.join(folder);
        write_package(&package, name, "1.0.0", description, namespace, topics);
        std::fs::write(
            package.join(".Rprofile"),
            format!(
                ".libPaths(c(\"{}\", .libPaths()))\n",
                self.library().display()
            ),
        )
        .unwrap();
        package
    }

    /// Save `R/use.R` and return its URI.
    fn document(&self, package: &Path, text: &str) -> String {
        let path = package.join("R/use.R");
        std::fs::write(&path, text).unwrap();
        url::Url::from_file_path(path).unwrap().to_string()
    }

    fn start(&self) -> Server {
        let mut command = oak_command();
        command
            .arg("--r-executable")
            .arg(&self.wrapper)
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("OAK_TEST_REAL_R", &self.r)
            .env("OAK_TEST_HELP_DIR", &self.root)
            .env("OAK_HELP_RENDERING_ENABLED", "1")
            // No source fetching keeps library completions from waiting on
            // the network.
            .env("OAK_SOURCE_FETCHING_ENABLED", "0")
            .current_dir(&self.root);
        Server::spawn(command)
    }

    /// Hold `label`'s renders until [`Self::release()`].
    fn gate(&self, label: &str) {
        std::fs::write(self.root.join(format!("gate-{label}")), "").unwrap();
    }

    fn release(&self, label: &str) {
        std::fs::write(self.root.join(format!("release-{label}")), "").unwrap();
    }

    /// Close a released gate again.
    fn hold(&self, label: &str) {
        std::fs::remove_file(self.root.join(format!("release-{label}"))).unwrap();
    }

    fn starts(&self, label: &str) -> usize {
        std::fs::read_to_string(self.root.join(format!("starts-{label}")))
            .map_or(0, |text| text.lines().count())
    }

    /// The staged package directory passed to `label`'s `count`th render.
    fn staged(&self, label: &str, count: usize) -> PathBuf {
        self.root.join(format!("staged-{label}-{count}"))
    }

    /// The topic passed to `label`'s `count`th render.
    fn staged_topic(&self, label: &str, count: usize) -> PathBuf {
        self.root.join(format!("topic-{label}-{count}.Rd"))
    }

    #[track_caller]
    fn wait_for_starts(&self, server: &mut Server, label: &str, count: usize) {
        let deadline = Instant::now() + R_WAIT;
        while self.starts(label) < count {
            assert!(Instant::now() < deadline, "No workspace render for {label}");
            match server.try_receive(Duration::from_millis(25)) {
                Ok(message) => server.inbox.push(message),
                Err(mpsc::RecvTimeoutError::Timeout) => {},
                Err(err) => panic!("Language server disconnected: {err}"),
            }
        }
        assert_eq!(self.starts(label), count);
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // Don't strand the wrapper at a gate on an assertion failure.
        if let Err(err) = std::fs::write(self.root.join("release-all"), "") {
            eprintln!("Failed to release workspace renders: {err}");
        }
    }
}

fn write_package(
    package: &Path,
    name: &str,
    version: &str,
    description: &str,
    namespace: &str,
    topics: &[(&str, Vec<u8>)],
) {
    std::fs::create_dir_all(package.join("R")).unwrap();
    std::fs::create_dir_all(package.join("man/macros")).unwrap();
    std::fs::write(
        package.join("DESCRIPTION"),
        format!(
            "Package: {name}\nVersion: {version}\nTitle: Fixture\nDescription: Fixture.\n\
             License: MIT\nAuthor: Oak\nMaintainer: Oak <oak@example.com>\nEncoding: UTF-8\n{description}"
        ),
    )
    .unwrap();
    std::fs::write(package.join("NAMESPACE"), namespace).unwrap();
    let code = if name == "devpkg" { DEV_CODE } else { "" };
    std::fs::write(package.join("R/code.R"), code).unwrap();
    for (file, bytes) in topics {
        std::fs::write(package.join("man").join(file), bytes).unwrap();
    }
}

#[track_caller]
fn read(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => panic!("Can't read {path}: {err}", path = path.display()),
    }
}

fn install_package(r: &Path, library: &Path, package: &Path) {
    let output = Command::new(r)
        .args(["CMD", "INSTALL", "--no-test-load"])
        .arg(format!("--library={}", library.display()))
        .arg(package)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Write `contents` and make sure the modification time moves forward, so
/// a same-size save gets a new file revision on coarse-grained filesystems.
fn save(path: &Path, contents: impl AsRef<[u8]>) {
    let before = std::fs::metadata(path).unwrap().modified().unwrap();
    std::fs::write(path, contents).unwrap();
    let file = File::options().write(true).open(path).unwrap();
    if file.metadata().unwrap().modified().unwrap() <= before {
        file.set_modified(before + Duration::from_secs(1)).unwrap();
    }
}

fn initialize_workspace(server: &mut Server, roots: &[&Path]) {
    let folders: Vec<_> = roots
        .iter()
        .map(|root| {
            let uri = url::Url::from_directory_path(root).unwrap().to_string();
            json!({"uri":uri, "name":root.file_name().unwrap().to_str().unwrap()})
        })
        .collect();
    server.request(
        "initialize",
        json!({"processId":null,
            "capabilities":{"workspace":{"didChangeWatchedFiles":{
                "dynamicRegistration":true, "relativePatternSupport":true
            }}},
            "workspaceFolders":folders
        }),
    );
    server.send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}));
}

/// Wait for a watcher registration that includes a watcher matching `wanted`.
fn wait_for_watcher(server: &mut Server, wanted: impl Fn(&Value) -> bool) -> Value {
    server.wait_message(LIBRARY_WAIT, |message| {
        message["method"] == "client/registerCapability" &&
            message["params"]["registrations"]
                .as_array()
                .is_some_and(|registrations| {
                    registrations.iter().any(|registration| {
                        registration["registerOptions"]["watchers"]
                            .as_array()
                            .is_some_and(|watchers| watchers.iter().any(&wanted))
                    })
                })
    })
}

fn notify(server: &mut Server, changes: &[(&Path, u32)]) {
    let changes: Vec<_> = changes
        .iter()
        .map(|(path, kind)| (url::Url::from_file_path(path).unwrap().to_string(), *kind))
        .collect();
    let changes: Vec<_> = changes
        .iter()
        .map(|(uri, kind)| (uri.as_str(), *kind))
        .collect();
    notify_uris(server, &changes);
}

fn notify_uris(server: &mut Server, changes: &[(&str, u32)]) {
    let changes: Vec<_> = changes
        .iter()
        .map(|(uri, kind)| json!({"uri":uri, "type":kind}))
        .collect();
    server.send(
        json!({"jsonrpc":"2.0", "method":"workspace/didChangeWatchedFiles",
        "params":{"changes":changes}}),
    );
}

/// Return once the server has handled every earlier notification.
fn sync(server: &mut Server, uri: &str) {
    server.request(
        "textDocument/documentSymbol",
        json!({"textDocument":{"uri":uri}}),
    );
}

/// Wait until the document's environment resolves its library paths, seen
/// through a complete `tools::` completion on `line`.
fn wait_for_libraries(server: &mut Server, uri: &str, line: u32) {
    let deadline = Instant::now() + LIBRARY_WAIT;
    loop {
        let result = server.request("textDocument/completion", at(uri, line, 7));
        if result["isIncomplete"] == false &&
            result["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["label"] == "Rd2HTML")
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Libraries did not resolve: {result}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// Complete at `(line, character)` until the complete answer has `label`.
fn wait_for_completion_item(
    server: &mut Server,
    uri: &str,
    (line, character): (u32, u32),
    label: &str,
) -> Value {
    let deadline = Instant::now() + LIBRARY_WAIT;
    loop {
        let result = server.request("textDocument/completion", at(uri, line, character));
        if result["isIncomplete"] == false &&
            let Some(item) = result["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["label"] == label)
        {
            return item.clone();
        }
        assert!(
            Instant::now() < deadline,
            "No completion item {label}: {result}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// The contents of a hover on the callee at the start of `line`.
fn hover(server: &mut Server, uri: &str, line: u32) -> Value {
    server.request("textDocument/hover", at(uri, line, 2))["contents"].clone()
}

/// Ask for the definition at `(line, character)` until a target's URI
/// contains `text`.
fn wait_for_definition(server: &mut Server, uri: &str, (line, character): (u32, u32), text: &str) {
    let deadline = Instant::now() + LIBRARY_WAIT;
    loop {
        let result = server.request("textDocument/definition", at(uri, line, character));
        let targets = result.as_array().cloned().unwrap_or_default();
        if targets.iter().any(|target| {
            target["targetUri"]
                .as_str()
                .is_some_and(|target| target.contains(text))
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Expected {text:?} in definition: {result}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Hover at `(line, character)` until the page contains `text`.
fn wait_for_hover(
    server: &mut Server,
    uri: &str,
    (line, character): (u32, u32),
    text: &str,
) -> Value {
    let deadline = Instant::now() + LIBRARY_WAIT;
    loop {
        let contents =
            server.request("textDocument/hover", at(uri, line, character))["contents"].clone();
        if contents["value"]
            .as_str()
            .is_some_and(|value| value.contains(text))
        {
            return contents;
        }
        assert!(
            Instant::now() < deadline,
            "Expected {text:?} in hover: {contents}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// The documentation of the first parameter in signature help at `(line,
/// character)`, or `Value::Null`.
fn parameter_doc(server: &mut Server, uri: &str, (line, character): (u32, u32)) -> Value {
    let help = server.request("textDocument/signatureHelp", at(uri, line, character));
    help["signatures"][0]["parameters"][0]
        .get("documentation")
        .cloned()
        .unwrap_or(Value::Null)
}

/// Poll signature help until the first parameter's docs contain `expected`,
/// or until it has none when `expected` is `None`.
fn wait_for_parameter_doc(
    server: &mut Server,
    uri: &str,
    position: (u32, u32),
    expected: Option<&str>,
) {
    let deadline = Instant::now() + LIBRARY_WAIT;
    loop {
        let doc = parameter_doc(server, uri, position);
        let done = match expected {
            Some(text) => doc["value"]
                .as_str()
                .is_some_and(|value| value.contains(text)),
            None => doc.is_null(),
        };
        if done {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Expected parameter docs {expected:?}: {doc}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn at(uri: &str, line: u32, character: u32) -> Value {
    json!({"textDocument":{"uri":uri},"position":{"line":line,"character":character}})
}

//! ashpd keeps one D-Bus connection for the whole process, served by a task on the tokio runtime
//! that opened it. mkc's desktop backend runs on a runtime of its own, which ends whenever the
//! desktop ends mkc's session. Seen live: when that runtime had opened the connection, every
//! later start waited on the portal forever. The agent therefore opens the connection on its own
//! runtime first; this checks that calls from later, short-lived runtimes are then answered.

#![cfg(target_os = "linux")]

use std::time::Duration;

/// Asks the portal for its RemoteDesktop version from a runtime that ends right after.
fn ask_from_a_runtime_that_ends() -> Result<u32, String> {
    std::thread::spawn(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| err.to_string())?;
        runtime.block_on(async {
            match tokio::time::timeout(
                Duration::from_secs(5),
                ashpd::desktop::remote_desktop::RemoteDesktop::new(),
            )
            .await
            {
                Ok(Ok(portal)) => Ok(portal.version()),
                Ok(Err(err)) => Err(err.to_string()),
                Err(_) => Err("no answer in 5 s".to_owned()),
            }
        })
    })
    .join()
    .map_err(|_| "the thread panicked".to_owned())?
}

#[test]
#[ignore = "needs a desktop session with xdg-desktop-portal"]
fn portal_calls_from_later_runtimes_are_answered() {
    let agent = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    agent.block_on(async {
        ashpd::desktop::remote_desktop::RemoteDesktop::new()
            .await
            .expect("the portal answers the agent's runtime");
    });
    for start in 1..=2 {
        assert!(
            ask_from_a_runtime_that_ends().is_ok(),
            "start {start} got no answer from the portal"
        );
    }
    drop(agent);
}

//! A message for the run that is under way, whose caller learns whether the run read it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use cyrup_core::StopReason;
use cyrup_provider::Provider;
use cyrup_provider::faux::{FauxProvider, FauxResponseStep, faux_assistant_message, faux_text};
use futures::StreamExt;
use tokio::sync::Notify;

use crate::{InputSource, SessionBuilder, SessionConfig, Steer, Steered, UserInput};

fn input(text: &str) -> UserInput {
    UserInput::text(text, InputSource::Rpc)
}

#[tokio::test]
async fn a_message_comes_back_only_when_no_run_has_read_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (cwd, agent_dir) = (tmp.path().join("project"), tmp.path().join("agent"));
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();

    let (asked, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let faux = Arc::new(FauxProvider::new());
    let held = FauxResponseStep::async_factory({
        let (asked, answer) = (Arc::clone(&asked), Arc::clone(&answer));
        move |_, _, _, _| {
            let (asked, answer) = (Arc::clone(&asked), Arc::clone(&answer));
            async move {
                asked.notify_one();
                answer.notified().await;
                faux_assistant_message(vec![faux_text("one")], StopReason::Stop)
            }
        }
    });
    let second = faux_assistant_message(vec![faux_text("two")], StopReason::Stop);
    faux.set_response_steps(vec![held, second.into()]);
    let provider: Arc<dyn Provider> = Arc::<FauxProvider>::clone(&faux);
    let session = SessionBuilder::new(provider, SessionConfig::new(&cwd, &agent_dir))
        .build()
        .await
        .unwrap()
        .into_shared();

    assert!(matches!(
        session.steer_run(input("early")).await.unwrap(),
        Steer::Idle
    ));
    assert_eq!(session.pending_message_count(), 0);

    let mut events = session.prompt(input("go")).await.unwrap();
    asked.notified().await;
    let mut queued: Vec<Steered> = Vec::new();
    for text in ["same", "other", "same"] {
        let Steer::Queued(steered) = session.steer_run(input(text)).await.unwrap() else {
            panic!("a run is under way");
        };
        queued.push(steered);
    }

    // Of two that are the same, one comes back for each time that it was queued.
    let last = queued.pop().unwrap();
    let back = session.take_back(vec![last]).await;
    assert_eq!(back.len(), 1);
    assert_eq!(back.first().unwrap().text, "same");
    assert!(!back.first().unwrap().expand_templates);
    let mut left = session.steering_messages();
    left.sort();
    assert_eq!(left, ["other", "same"]);

    answer.notify_one();
    while events.next().await.is_some() {}
    session.wait_for_idle().await;
    // The run read one, and then the other one.
    assert!(session.take_back(queued).await.is_empty());
    assert_eq!(session.pending_message_count(), 0);
}

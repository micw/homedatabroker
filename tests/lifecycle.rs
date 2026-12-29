use homedatabroker::runtime::{Supervisor, health::Probes};
use std::{future::pending, time::Duration};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep},
};

#[tokio::test(start_paused = true)]
async fn idle_and_reconnecting_workers_stay_ready_then_drain_unready() {
    let mut tasks = Supervisor::default();
    let health = tasks.health();
    let draining = health.clone();
    assert_eq!(
        health.probes(),
        Probes {
            live: true,
            ready: false
        }
    );
    let (release, closed) = oneshot::channel::<()>();
    tasks.output(|worker| async move {
        worker.checkpoint();
        tokio::pin!(closed);
        loop {
            tokio::select! {
                _ = &mut closed => break,
                _ = sleep(Duration::from_secs(5)) => worker.checkpoint(),
            }
        }
        assert_eq!(
            draining.probes(),
            Probes {
                live: true,
                ready: false
            }
        );
        Ok(())
    });
    tasks.source(|worker| async move {
        let _owned_by_source = release;
        // Local setup takes time. Remote subscriptions never succeed in this test.
        sleep(Duration::from_secs(2)).await;
        loop {
            worker.checkpoint();
            sleep(Duration::from_secs(10)).await;
        }
    });
    let result = tasks
        .run(async {
            sleep(Duration::from_secs(1)).await;
            assert!(!health.probes().ready);
            sleep(Duration::from_secs(90)).await;
            assert_eq!(
                health.probes(),
                Probes {
                    live: true,
                    ready: true
                }
            );
        })
        .await;
    assert_eq!(result, Ok(()));
    assert!(!health.probes().live);
}

#[tokio::test(start_paused = true)]
async fn stuck_worker_fails_even_when_the_executor_can_answer() {
    let mut tasks = Supervisor::default();
    let health = tasks.health();
    tasks.source(|worker| async move {
        worker.checkpoint();
        pending().await
    });
    assert_eq!(tasks.run(pending()).await, Err("worker watchdog expired"));
    assert_eq!(
        health.probes(),
        Probes {
            live: false,
            ready: false
        }
    );
}

#[test]
fn abandoned_blocking_io_does_not_keep_the_runtime_alive() {
    use std::{sync::mpsc, thread};
    let (release, locked) = mpsc::channel::<()>();
    let (done, returned) = mpsc::channel();
    let supervisor = thread::spawn(move || {
        homedatabroker::runtime::block_on(async {
            let (started, wait) = oneshot::channel();
            tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = locked.recv();
            });
            wait.await.unwrap();
        })
        .unwrap();
        done.send(()).unwrap();
    });
    let outcome = returned.recv_timeout(Duration::from_secs(3));
    drop(release);
    supervisor.join().unwrap();
    outcome.unwrap();
}

#[tokio::test(start_paused = true)]
async fn slow_and_hung_outputs_share_one_deadline() {
    let mut tasks = Supervisor::default();
    tasks.output(|_| async {
        sleep(Duration::from_secs(15)).await;
        Ok(())
    });
    tasks.output(|_| pending());
    let start = Instant::now();
    let result = tasks.run(async {}).await;
    assert_eq!(result, Err("shutdown deadline exceeded"));
    assert_eq!(start.elapsed(), Duration::from_secs(20));
}

use std::path::PathBuf;

use harwness_sdk::fleet::{FleetCompileOutcome, FleetCompileReceipt, FleetWorkerProfile};

use super::hosted_turn::{read_profile, read_text, sdk_context};

#[path = "compile/owner.rs"]
pub(super) mod owner;

pub(super) enum Action {
    Start {
        hub_profile: PathBuf,
        worker_profile: PathBuf,
        worker_control: String,
        registration: String,
        approval: String,
    },
    Lookup {
        worker_profile: PathBuf,
        worker_control: String,
        receipt: PathBuf,
    },
}

pub(super) fn run(home: Option<PathBuf>, action: Action) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "fleet compile client runtime unavailable")?;
    let outcome = runtime.block_on(dispatch(home, action))?;
    let json = serde_json::to_string(&outcome)
        .map_err(|_| "fleet compile response could not be encoded")?;
    println!("{json}");
    Ok(())
}

async fn dispatch(home: Option<PathBuf>, action: Action) -> Result<FleetCompileOutcome, String> {
    match action {
        Action::Start {
            hub_profile,
            worker_profile,
            worker_control,
            registration,
            approval,
        } => {
            let hub = read_profile(&hub_profile)?;
            let original_worker = read_profile(&worker_profile)?;
            let profile = FleetWorkerProfile::new(original_worker.clone(), &worker_control)
                .map_err(|error| error.to_string())?;
            let approval = super::fixed_pin(&approval)
                .ok_or("compile approval needs a lowercase 32-byte digest")?;
            let (context, current) = sdk_context(home, &[hub.clone(), original_worker]).await?;
            let fleet = context
                .fleet(&hub, None)
                .map_err(|error| error.to_string())?
                .with_current_trust(move |peer| current(peer));
            let snapshot = fleet.snapshot().await.map_err(|error| error.to_string())?;
            let worker = fleet
                .select_worker(&snapshot, &profile)
                .map_err(|error| error.to_string())?;
            let mut compile = fleet
                .prepare_compile(&worker, &registration, approval)
                .map_err(|error| error.to_string())?;
            let token = compile
                .receipt()
                .token()
                .map_err(|error| error.to_string())?;
            eprintln!("Fleet receipt {token}");
            fleet
                .submit_compile(&mut compile)
                .await
                .map_err(|error| error.to_string())
        }
        Action::Lookup {
            worker_profile,
            worker_control,
            receipt,
        } => {
            let original_worker = read_profile(&worker_profile)?;
            let worker = FleetWorkerProfile::new(original_worker.clone(), &worker_control)
                .map_err(|error| error.to_string())?;
            let receipt = FleetCompileReceipt::parse(&read_text(&receipt, 8 * 1024)?)
                .map_err(|error| error.to_string())?;
            let (context, current) = sdk_context(home, &[original_worker]).await?;
            context
                .fleet_receipts()
                .with_current_trust(move |peer| current(peer))
                .compile(&worker, &receipt)
                .await
                .map_err(|error| error.to_string())
        }
    }
}

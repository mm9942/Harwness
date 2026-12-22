//! Projekte und ihr Gedächtnis für die Webseite. Nur der HTTP-Adapter liefert
//! den gebundenen Zugang; der Sitzungs-Host prüft jede Anfrage noch einmal.

use harw_macros::operation;
use harw_operations::{FromRawArgs, OpContext, OpError, OpOutput};
use harw_web::projects::{ProjectRequest, ProjectsHttp};

#[derive(serde::Deserialize, Default)]
#[serde(transparent)]
struct Arguments(Option<ProjectRequest>);

impl FromRawArgs for Arguments {
    fn from_raw_args(_: &[String]) -> Result<Self, OpError> {
        Err(OpError::InvalidArguments(
            "projects require a web request".into(),
        ))
    }
}

#[operation(
    name = "project.client",
    summary = "Zeigt Projekte und ihr Gedächtnis und ändert sie nach einer Bestätigung.",
    domain = "session",
    permission = "owner",
    web(path = "/api/projects", method = "post", approval = "none")
)]
async fn project_client(ctx: &OpContext, args: Arguments) -> Result<OpOutput, OpError> {
    let request = args
        .0
        .ok_or_else(|| OpError::InvalidArguments("project request required".into()))?;
    let transport = ctx
        .service::<ProjectsHttp>()
        .ok_or_else(|| OpError::NotAvailable("projects unavailable".into()))?;
    transport.invoke(ctx, request).await
}

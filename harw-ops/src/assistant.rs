//! Only the HTTP adapter supplies a bound browser access proof. The typed
//! SDK checks the enrolled device, selection and individual grants again.

use harw_macros::operation;
use harw_operations::{FromRawArgs, OpContext, OpError, OpOutput};
use harw_web::assistant::{AssistantHttp, AssistantRequest};

#[derive(serde::Deserialize, Default)]
#[serde(transparent)]
struct Arguments(Option<AssistantRequest>);

impl FromRawArgs for Arguments {
    fn from_raw_args(_: &[String]) -> Result<Self, OpError> {
        Err(OpError::InvalidArguments(
            "assistant requires a web request".into(),
        ))
    }
}

#[operation(
    name = "assistant.client",
    summary = "Verbindet eine bestätigte Browsersitzung mit dem persönlichen UIA-Gerät.",
    domain = "session",
    permission = "operator",
    web(path = "/api/assistant", method = "post", approval = "none")
)]
async fn assistant_client(ctx: &OpContext, args: Arguments) -> Result<OpOutput, OpError> {
    let request = args
        .0
        .ok_or_else(|| OpError::InvalidArguments("assistant request required".into()))?;
    let transport = ctx
        .service::<AssistantHttp>()
        .ok_or_else(|| OpError::NotAvailable("assistant unavailable".into()))?;
    transport.invoke(ctx, request).await
}

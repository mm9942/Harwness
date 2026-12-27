//! Explicit, one-shot conversational app-model route. Reuse the same pinned
//! provider execution boundary as translation; no tools, browser data, fallback,
//! implicit history, or remote/UIA authority.
use super::{ProviderStore, ensure_outside_runtime, internal, ROUTE_WRITES,
    local_translation::{Pin, unavailable, REVIEW_TTL, MAX_INPUT_BYTES, MAX_OUTPUT}};
use crate::{secrets::KeystoreSecretResolver, types::MobileError};
use harw_config::app_models::AppModelRole;
use harw_types::cancel::{CancelReason, CancelToken};
use std::{sync::{Arc, Mutex}, time::Instant};
use zeroize::Zeroizing;

#[derive(Clone,uniffi::Record)]
pub struct LocalChatReview {
    pub provider:String,pub model:String,pub endpoint:String,
    pub input_bytes:u32,pub max_output_tokens:u32,
}
#[derive(uniffi::Record)]
pub struct LocalChatCandidate {pub text:String,pub input_tokens:u64,pub output_tokens:u64}
#[derive(uniffi::Object)]
pub struct LocalChatPermit {
    pin:Pin,secrets:KeystoreSecretResolver,review:LocalChatReview,
    prompt:Mutex<Option<Zeroizing<String>>>,created:Instant,cancel:CancelToken,
}
fn valid_message(text:&str,limit:usize)->bool {
    !text.trim().is_empty() && text.len()<=limit && text.chars().all(|c|!c.is_control()||matches!(c,'\n'|'\r'|'\t'))
}
#[uniffi::export]
impl ProviderStore {
    pub fn prepare_local_chat(&self,prompt:String)->Result<Arc<LocalChatPermit>,MobileError> {
        ensure_outside_runtime()?;
        let prompt=Zeroizing::new(prompt);
        if !valid_message(&prompt,MAX_INPUT_BYTES){return Err(internal("Invalid or oversized local chat message"));}
        let _lock=ROUTE_WRITES.lock().map_err(|_|unavailable())?;
        let(pin,_)=Pin::capture(&self.home,&self.secrets,AppModelRole::Chat)?;
        let review=LocalChatReview{provider:pin.target.provider.clone(),model:pin.target.id.clone(),endpoint:pin.endpoint.clone(),
            input_bytes:prompt.len() as u32,max_output_tokens:MAX_OUTPUT};
        Ok(Arc::new(LocalChatPermit{pin,secrets:self.secrets.clone(),review,prompt:Mutex::new(Some(prompt)),created:Instant::now(),cancel:CancelToken::new()}))
    }
}
#[uniffi::export]
impl LocalChatPermit {
    pub fn review(&self)->LocalChatReview{self.review.clone()}
    pub fn cancel(&self){self.cancel.cancel(CancelReason::User);if let Ok(mut input)=self.prompt.lock(){input.take();}}
    pub fn execute_confirmed(&self,fresh_prompt:String)->Result<LocalChatCandidate,MobileError>{
        ensure_outside_runtime()?;
        let fresh=Zeroizing::new(fresh_prompt);
        let prompt=self.prompt.lock().map_err(|_|unavailable())?.take().ok_or_else(unavailable)?;
        if *fresh!=*prompt||self.created.elapsed()>REVIEW_TTL||self.cancel.is_cancelled(){return Err(unavailable());}
        let response=self.pin.respond(&self.secrets,self.created,&self.cancel,prompt.as_str(),
            "You are a conversational assistant. Reply to the user's message as text. No tools, external actions or hidden browser context are available.")?;
        let text=response.message.ok_or_else(unavailable)?;
        if !valid_message(&text,65536){return Err(internal("Invalid local chat response"));}
        Ok(LocalChatCandidate{text,input_tokens:response.usage.prompt_tokens(),output_tokens:response.usage.output_tokens})
    }
}

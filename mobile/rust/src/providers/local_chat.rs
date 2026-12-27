//! Explicit, one-shot conversational app-model route. Reuse the same pinned
//! provider execution boundary as translation; no tools, browser data, fallback,
//! implicit history, or remote/UIA authority.
use super::{ProviderStore, ensure_outside_runtime, internal, ROUTE_WRITES,app_models::ExternalRolePin,
    local_translation::{Pin, unavailable, REVIEW_TTL, MAX_INPUT_BYTES, MAX_OUTPUT}};
use crate::{secrets::KeystoreSecretResolver, types::MobileError};
use harw_config::app_models::{AppModelRole,AppModelSelection};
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
const CHAT_INSTRUCTION:&str="You are a conversational assistant. Reply to the user's message as text. No tools, external actions or hidden browser context are available.";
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
            CHAT_INSTRUCTION)?;
        let text=response.message.ok_or_else(unavailable)?;
        if !valid_message(&text,65536){return Err(internal("Invalid local chat response"));}
        Ok(LocalChatCandidate{text,input_tokens:response.usage.prompt_tokens(),output_tokens:response.usage.output_tokens})
    }
}

/// Local review/one-shot reference only, with the actual authorized account
/// owner performing the network operation and checking its live OAuth grant.
#[derive(Clone,uniffi::Record)]
pub struct ExternalChatReview{
    pub provider:String,pub account:String,pub model:String,pub input_bytes:u32,pub output_limit:u32,
}
#[derive(uniffi::Record)]
pub struct ExternalChatRequest{pub prompt:String,pub instruction:String,pub output_limit:u32}
enum ExternalChatState{Prepared(Zeroizing<String>),Awaiting([u8;32]),Closed}
#[derive(uniffi::Object)]
pub struct ExternalChatPermit{
    pin:ExternalRolePin,review:ExternalChatReview,created:Instant,state:Mutex<ExternalChatState>,
}
#[uniffi::export]
impl ProviderStore{
    pub fn prepare_external_chat(&self,provider:String,account:String,model:String,prompt:String)->Result<Arc<ExternalChatPermit>,MobileError>{
        ensure_outside_runtime()?;
        let prompt=Zeroizing::new(prompt);
        if !valid_message(&prompt,MAX_INPUT_BYTES){return Err(internal("Invalid or oversized local chat message"));}
        let _lock=ROUTE_WRITES.lock().map_err(|_|unavailable())?;
        let pin=ExternalRolePin::capture(&self.home,AppModelRole::Chat,
            AppModelSelection::External{provider:provider.clone(),account:account.clone(),model:model.clone()})?;
        let review=ExternalChatReview{provider,account,model,input_bytes:prompt.len() as u32,output_limit:MAX_OUTPUT};
        Ok(Arc::new(ExternalChatPermit{pin,review,created:Instant::now(),state:Mutex::new(ExternalChatState::Prepared(prompt))}))
    }
}
#[uniffi::export]
impl ExternalChatPermit{
    pub fn review(&self)->ExternalChatReview{self.review.clone()}
    pub fn cancel(&self){if let Ok(mut state)=self.state.lock(){*state=ExternalChatState::Closed;}}
    pub fn take_confirmed(&self,fresh_prompt:String)->Result<ExternalChatRequest,MobileError>{
        ensure_outside_runtime()?;
        let fresh=Zeroizing::new(fresh_prompt);
        if self.created.elapsed()>REVIEW_TTL||!self.pin.current(){self.cancel();return Err(unavailable());}
        let mut state=self.state.lock().map_err(|_|unavailable())?;
        let ExternalChatState::Prepared(prompt)=std::mem::replace(&mut *state,ExternalChatState::Closed)else{return Err(unavailable());};
        if *fresh!=*prompt{return Err(unavailable());}
        *state=ExternalChatState::Awaiting(*blake3::hash(prompt.as_bytes()).as_bytes());
        Ok(ExternalChatRequest{prompt:prompt.to_string(),instruction:CHAT_INSTRUCTION.into(),output_limit:self.review.output_limit})
    }
    pub fn is_current(&self,fresh_prompt:String)->bool{
        let fresh=Zeroizing::new(fresh_prompt);
        self.created.elapsed()<=REVIEW_TTL&&self.pin.current()&&self.state.lock().is_ok_and(|s|
            matches!(&*s,ExternalChatState::Awaiting(digest)if digest==blake3::hash(fresh.as_bytes()).as_bytes()))
    }
    pub fn finish_confirmed(&self,fresh_prompt:String,text:String,output_tokens:u64)->Result<String,MobileError>{
        ensure_outside_runtime()?;
        let fresh=Zeroizing::new(fresh_prompt);
        if self.created.elapsed()>REVIEW_TTL||!self.pin.current(){self.cancel();return Err(unavailable());}
        let mut state=self.state.lock().map_err(|_|unavailable())?;
        let ExternalChatState::Awaiting(digest)=std::mem::replace(&mut *state,ExternalChatState::Closed)else{return Err(unavailable());};
        if digest!=*blake3::hash(fresh.as_bytes()).as_bytes()||output_tokens==0||output_tokens>u64::from(self.review.output_limit)||
            !valid_message(&text,65536){return Err(unavailable());}
        Ok(text)
    }
}

//! Whole-document planning over renderer-owned identities. The caller supplies
//! conservative token estimates from its chosen wire encoding and model
//! metadata; this module neither tokenizes for arbitrary vendors nor sends.
use crate::live::{self,Error,Patch,Snapshot};
use std::ops::Range;

pub const MAX_DOCUMENT_SLOTS:usize=512;
pub const MAX_DOCUMENT_SOURCE_BYTES:usize=128*1024;
const REQUEST_OVERHEAD:usize=1024;
const ANSWER_OVERHEAD:usize=64;
const MAX_CALLS:usize=32;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Limits { pub context_tokens:usize,pub output_tokens:usize }
impl Limits {
    /// A reported configuration is an upper bound, not a guarantee of service
    /// availability. Unknown fields use conservative defaults, never unlimited.
    pub fn from_model(context:Option<u64>,output:Option<u64>)->Self {
        Self{context_tokens:context.unwrap_or(16384).min(262144) as usize,
             output_tokens:output.unwrap_or(4096).min(65536) as usize}
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Measure {pub input:usize,pub output:usize}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Batch {pub range:Range<usize>,pub estimated_input:usize,pub max_output_tokens:usize}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct DocumentPlan {identity:live::Plan,batches:Vec<Batch>}
impl DocumentPlan {
    pub fn snapshot(&self)->&Snapshot {self.identity.snapshot()}
    pub fn batches(&self)->&[Batch]{&self.batches}
    pub fn compile(&self,current:&Snapshot,values:Vec<String>)->Result<Patch,Error>{self.identity.compile(current,values)}
}
fn fits(m:Measure,l:Limits)->bool {
    m.output.checked_add(ANSWER_OVERHEAD).is_some_and(|o|o<=l.output_tokens &&
        m.input.checked_add(REQUEST_OVERHEAD).and_then(|i|i.checked_add(o)).is_some_and(|sum|sum<=l.context_tokens))
}
fn add(a:Measure,b:Measure)->Result<Measure,Error>{Ok(Measure{input:a.input.checked_add(b.input).ok_or(Error::Value)?,output:a.output.checked_add(b.output).ok_or(Error::Value)?})}
fn batch(range:Range<usize>,m:Measure)->Batch{Batch{range,estimated_input:m.input+REQUEST_OVERHEAD,max_output_tokens:m.output+ANSWER_OVERHEAD}}
/// Greedy consecutive groups: no fixed slots-per-request limit. Every group
/// remains indivisible; only a measured budget boundary creates a new request.
pub fn compile_document(snapshot:Snapshot,measures:&[Measure],limits:Limits)->Result<DocumentPlan,Error>{
    let identity=live::lower_document(snapshot)?;
    let slots=&identity.snapshot().slots;
    if slots.len()!=measures.len()||slots.len()>MAX_DOCUMENT_SLOTS||measures.iter().any(|m|m.input==0||m.output==0){return Err(Error::Coverage)}
    let mut batches=Vec::new();let mut start=0;let mut pos=0;let mut total=Measure{input:0,output:0};
    while pos<slots.len(){
        let mut end=pos+1;while end<slots.len()&&slots[end].group==slots[pos].group{end+=1;}
        let group=measures[pos..end].iter().copied().try_fold(Measure{input:0,output:0},add)?;
        if !fits(group,limits){return Err(Error::Value)}
        let combined=add(total,group)?;
        if pos>start&&!fits(combined,limits){batches.push(batch(start..pos,total));start=pos;total=group;}
        else{total=combined;}
        pos=end;
    }
    batches.push(batch(start..slots.len(),total));
    if batches.len()>MAX_CALLS{return Err(Error::Coverage)}
    Ok(DocumentPlan{identity,batches})
}

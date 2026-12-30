//! Optional CPU encoder for one anonymous selected own-project Memory input.
//! Fact metadata, feedback, and context each have independent parameters.
//! Fusion is a separate neural path; none of the embeddings adjudicates truth,
//! promotes a fact, learns automatically or authorizes a Dream operation.
use harw_memory::{FactType,revision_feedback::SelectedFeedback,
    routing::mounted_facts::LocalMemoryFeatureInput};
use harw_native_model::{Cancellation,Engine,Error,VerifiedPackage};

pub const LOCAL_MEMORY_INTERFACE_V1:&[u8]=
    b"harwness.local-memory-features/v1:LocalMemoryFeatureInput->LocalMemoryEmbeddings;factory/v1:VerifiedPackage->LocalMemoryCpu";
const MAGIC:&[u8;8]=b"HWMEM001";
const WIDTH:usize=8;
const FACT_END:usize=9*WIDTH;
const FEEDBACK_END:usize=FACT_END+11*WIDTH;
const CONTEXT_END:usize=FEEDBACK_END+5*WIDTH;
const COUNT:usize=CONTEXT_END+25*WIDTH;

pub struct LocalMemoryCpu {
    weights:[f32;COUNT],
}

#[derive(Clone,PartialEq)]
pub struct LocalMemoryEmbeddings {
    fact:[f64;WIDTH],
    feedback:[f64;WIDTH],
    context:[f64;WIDTH],
    fused:[f64;WIDTH],
}
impl LocalMemoryEmbeddings {
    pub fn fact(&self)->&[f64;WIDTH] { &self.fact }
    pub fn feedback(&self)->&[f64;WIDTH] { &self.feedback }
    pub fn context(&self)->&[f64;WIDTH] { &self.context }
    pub fn fused(&self)->&[f64;WIDTH] { &self.fused }
}

/// Only a separately selected and authenticated immutable package can be
/// constructed. This is not a registry entry, live source or inference grant.
pub fn local_memory_cpu_v1_factory(package:VerifiedPackage<'_>)->Result<LocalMemoryCpu,Error> {
    if package.interface()!=LOCAL_MEMORY_INTERFACE_V1 { return Err(Error::PackageMismatch); }
    LocalMemoryCpu::decode(package.weights())
}

impl LocalMemoryCpu {
    fn decode(bytes:&[u8])->Result<Self,Error> {
        if bytes.len()!=MAGIC.len()+COUNT*4 || !bytes.starts_with(MAGIC) {
            return Err(Error::PackageMismatch);
        }
        let mut weights=[0.0;COUNT];
        for (out,chunk) in weights.iter_mut().zip(bytes[MAGIC.len()..].chunks_exact(4)) {
            let raw=<[u8;4]>::try_from(chunk).map_err(|_|Error::PackageMismatch)?;
            *out=f32::from_le_bytes(raw);
            if !out.is_finite() || out.abs()>10_000.0 { return Err(Error::PackageMismatch); }
        }
        Ok(Self { weights })
    }
}

/// Exact counts remain typed through the source. The neural representation
/// alone uses log1p (and f64 rounding for very large u64 counts).
fn count(value:u64)->f64 { (value as f64).ln_1p() }

fn project(input:&LocalMemoryFeatureInput)->([f64;8],[f64;10],[f64;4]) {
    let mut fact=[0.0;8];
    fact[match input.kind() {
        FactType::Fact=>0,FactType::Decision=>1,FactType::Preference=>2,
        FactType::Pitfall=>3,FactType::Reference=>4,
    }]=1.0;
    fact[5]=f64::from(input.stored_confidence());
    if let Some(age)=input.age_seconds() { fact[6]=1.0; fact[7]=count(age); }
    let mut feedback=[0.0;10];
    let state=match input.feedback() {
        SelectedFeedback::NotSelected=>0,
        SelectedFeedback::FileMissing=>1,
        SelectedFeedback::NoRevisionRow=>2,
        SelectedFeedback::Observed { delivered,mentions,correction_hints,tool_ok,tool_errors }=>{
            let counts=[delivered,mentions,correction_hints,tool_ok,tool_errors].map(count);
            feedback[..5].copy_from_slice(&counts);
            3
        },
        SelectedFeedback::Unavailable=>4,
    };
    feedback[5+state]=1.0;
    let mut context=[0.0;4];
    if let Some(values)=input.context() {
        for (out,value) in context[..3].iter_mut().zip(values) {
            *out=count(u64::from(value));
        }
        context[3]=1.0;
    }
    (fact,feedback,context)
}

fn layer<const N:usize>(weights:&[f32],input:[f64;N])->[f64;WIDTH] {
    std::array::from_fn(|j| {
        let row=&weights[j*(N+1)..(j+1)*(N+1)];
        let mut value=f64::from(row[0]);
        for (a,x) in row[1..].iter().zip(input) { value+=f64::from(*a)*x; }
        value.max(0.0)
    })
}
fn check_cancel(cancel:&Cancellation)->Result<(),Error> {
    if cancel.requested() { Err(Error::Cancelled) } else { Ok(()) }
}

impl Engine for LocalMemoryCpu {
    type Request=LocalMemoryFeatureInput;
    type Response=LocalMemoryEmbeddings;
    fn infer(&self,input:Self::Request,cancel:&Cancellation)->Result<Self::Response,Error> {
        check_cancel(cancel)?;
        let (f,b,c)=project(&input);
        let fact=layer(&self.weights[..FACT_END],f);
        check_cancel(cancel)?;
        let feedback=layer(&self.weights[FACT_END..FEEDBACK_END],b);
        check_cancel(cancel)?;
        let context=layer(&self.weights[FEEDBACK_END..CONTEXT_END],c);
        check_cancel(cancel)?;
        let mut joint=[0.0;3*WIDTH];
        joint[..WIDTH].copy_from_slice(&fact);
        joint[WIDTH..2*WIDTH].copy_from_slice(&feedback);
        joint[2*WIDTH..].copy_from_slice(&context);
        let fused=layer(&self.weights[CONTEXT_END..],joint);
        if fact.iter().chain(&feedback).chain(&context).chain(&fused).any(|x|!x.is_finite()) {
            return Err(Error::Unavailable);
        }
        check_cancel(cancel)?;
        Ok(LocalMemoryEmbeddings { fact,feedback,context,fused })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel,PackagePin};

    fn fixture()->(Vec<u8>,LocalMemoryFeatureInput) {
        let mut w=[0.0_f32;COUNT];
        w[2]=2.; w[6]=4.; w[7]=3.;
        w[FACT_END+9]=3.; w[FACT_END+11+1]=1.;
        w[FEEDBACK_END+4]=5.;
        w[CONTEXT_END+1]=1.; w[CONTEXT_END+9]=1.; w[CONTEXT_END+17]=1.;
        w[CONTEXT_END+25+10]=1.;
        let mut bytes=MAGIC.to_vec();
        for x in w { bytes.extend_from_slice(&x.to_le_bytes()); }
        let input=LocalMemoryFeatureInput::new(FactType::Decision,0.5,Some(0),
            SelectedFeedback::Observed { delivered:1,mentions:0,correction_hints:0,tool_ok:0,tool_errors:0 },
            Some([0,0,0])).unwrap();
        (bytes,input)
    }

    #[test]
    fn exact_reference_channels_and_verified_factory() {
        let (bytes,input)=fixture();
        let scope=ContentDigest::of(b"synthetic local memory fixture");
        let pin=PackagePin { interface:ContentDigest::of(LOCAL_MEMORY_INTERFACE_V1),
            weights:ContentDigest::of(&bytes) };
        let model=NativeModel::<LocalMemoryCpu>::default();
        model.start(pin,LOCAL_MEMORY_INTERFACE_V1,&bytes,scope,local_memory_cpu_v1_factory).unwrap();
        let output=model.infer_pinned(scope,pin,input.clone()).unwrap();
        assert_eq!(*output.fact(),[7.,0.,0.,0.,0.,0.,0.,0.]);
        assert_eq!(output.feedback()[0],3.);
        assert!((output.feedback()[1]-std::f64::consts::LN_2).abs()<1e-12);
        assert_eq!(*output.context(),[5.,0.,0.,0.,0.,0.,0.,0.]);
        assert_eq!(output.fused()[0],15.);
        assert!((output.fused()[1]-std::f64::consts::LN_2).abs()<1e-12);
        assert!(matches!(model.infer_pinned_cancellable(scope,pin,input,||true),Err(Error::Cancelled)));
        model.stop().unwrap();
        let wrong=b"foreign/v1";
        let wrong_pin=PackagePin { interface:ContentDigest::of(wrong),..pin };
        assert_eq!(model.start(wrong_pin,wrong,&bytes,scope,local_memory_cpu_v1_factory),Err(Error::PackageMismatch));
    }

    #[test]
    fn missing_age_feedback_and_context_are_not_observed_zeros() {
        let (bytes,_)=fixture();
        let model=LocalMemoryCpu::decode(&bytes).unwrap();
        let input=LocalMemoryFeatureInput::new(FactType::Decision,0.5,None,SelectedFeedback::Unavailable,None).unwrap();
        let output=model.infer(input,&Cancellation::default()).unwrap();
        assert_eq!((output.fact()[0],output.feedback()[0],output.context()[0],output.fused()[0]),(4.,0.,0.,4.));
        let input=LocalMemoryFeatureInput::new(FactType::Fact,0.5,Some(u64::MAX),
            SelectedFeedback::Observed { delivered:u64::MAX,mentions:u64::MAX,
                correction_hints:u64::MAX,tool_ok:u64::MAX,tool_errors:u64::MAX },
            Some([u32::MAX;3])).unwrap();
        let (f,b,c)=project(&input);
        assert!(f.iter().chain(&b).chain(&c).all(|x|x.is_finite()));
        assert!(f[7]>40.);
        assert!(LocalMemoryCpu::decode(&bytes[..bytes.len()-1]).is_err());
    }
}

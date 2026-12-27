//! Source pins identify model repositories, never file hashes or execution grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum License { Apache2, Mit, Mistral5Ecosystem }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role { PostTrainedPreview, Base, Encoder, Reranker }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Model {
    pub repo: &'static str,
    pub revision: &'static str,
    pub license: License,
    pub role: Role,
}

pub const M5_NANO: Model = Model {
    repo: "mistralai/NemoChonk-Nano-95B-A7B-Preview",
    revision: "001e8a39c5a0559a4da5683056bcc5547f0a2a18",
    license: License::Mistral5Ecosystem,
    role: Role::PostTrainedPreview,
};

pub const M5_FLASH: Model = Model {
    repo: "mistralai/NemoChonk-Flash-422B-A24B-Preview",
    revision: "5941d164b2d55751022d52304750b9878eafac29",
    license: License::Mistral5Ecosystem,
    role: Role::PostTrainedPreview,
};

pub const MINISTRAL_BASE: Model = Model {
    repo: "mistralai/Ministral-3-3B-Base-2512",
    revision: "6f9c4b12a95b139af68670a6713616b757923735",
    license: License::Apache2,
    role: Role::Base,
};

pub const QWEN_BASE: Model = Model {
    repo: "Qwen/Qwen3-0.6B-Base",
    revision: "da87bfb608c14b7cf20ba1ce41287e8de496c0cd",
    license: License::Apache2,
    role: Role::Base,
};

pub const QWEN_EMBED: Model = Model {
    repo: "Qwen/Qwen3-Embedding-0.6B",
    revision: "97b0c614be4d77ee51c0cef4e5f07c00f9eb65b3",
    license: License::Apache2,
    role: Role::Encoder,
};

pub const E5_SMALL: Model = Model {
    repo: "intfloat/multilingual-e5-small",
    revision: "614241f622f53c4eeff9890bdc4f31cfecc418b3",
    license: License::Mit,
    role: Role::Encoder,
};

pub const QWEN_RERANK: Model = Model {
    repo: "Qwen/Qwen3-Reranker-0.6B",
    revision: "e61197ed45024b0ed8a2d74b80b4d909f1255473",
    license: License::Apache2,
    role: Role::Reranker,
};

pub const INVENTORY: [Model; 7] = [
    M5_NANO, M5_FLASH, MINISTRAL_BASE, QWEN_BASE, QWEN_EMBED, E5_SMALL, QWEN_RERANK,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pool { MaskedMean, LastNonPadding }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder { E5Small, Qwen06At512, Qwen06Full }

impl Encoder {
    pub fn source(self) -> Model {
        match self { Self::E5Small => E5_SMALL, _ => QWEN_EMBED }
    }
    pub fn pool(self) -> Pool {
        match self { Self::E5Small => Pool::MaskedMean, _ => Pool::LastNonPadding }
    }
    pub fn full_width(self) -> usize {
        match self { Self::E5Small => 384, _ => 1024 }
    }
    pub fn width(self) -> usize {
        match self { Self::Qwen06At512 => 512, _ => self.full_width() }
    }
    pub fn max_model_tokens(self) -> usize {
        match self { Self::E5Small => 512, _ => 32768 }
    }
    pub fn query_prefix(self) -> &'static str {
        match self {
            Self::E5Small => "query: ",
            _ => "Instruct: Retrieve the relevant passage for the given query.\nQuery:",
        }
    }
    pub fn passage_prefix(self) -> &'static str {
        match self { Self::E5Small => "passage: ", _ => "" }
    }
}

use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: &str = "0.1";
pub const BOUNDED_DISCLAIMER: &str =
    "Bounded property checks only; passing checks do not prove the absence of bugs.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FnParam {
    pub name: String,
    pub ty: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFunction {
    pub name: String,
    pub qualified_path: String,
    pub module_path: Vec<String>,
    pub impl_type: Option<String>,
    pub is_pub: bool,
    pub is_async: bool,
    pub is_unsafe: bool,
    pub has_generics: bool,
    pub file_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: String,
    pub params: Vec<FnParam>,
    /// Serialized return type metadata included for coding-agent `--list-only` consumers.
    pub return_type: Option<String>,
    /// Whether the enclosing `impl` type visibly implements `Default` in the same file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impl_has_default: Option<bool>,
    /// Unit variants when the enclosing `impl` type is an enum defined in the same file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub impl_unit_variants: Vec<String>,
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VerificationBackend {
    #[default]
    Proptest,
    Kani,
}

impl VerificationBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            VerificationBackend::Proptest => "proptest",
            VerificationBackend::Kani => "kani",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GeneratorKind {
    Llm { provider: String, model: String },
    Template,
    Kani,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedHarness {
    pub function_name: String,
    pub test_name: String,
    pub generator: GeneratorKind,
    pub code: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl GeneratedHarness {
    pub fn backend(&self) -> VerificationBackend {
        match self.generator {
            GeneratorKind::Kani => VerificationBackend::Kani,
            GeneratorKind::Llm { .. } | GeneratorKind::Template => VerificationBackend::Proptest,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    CounterexampleFound,
    PassedBounded,
    TimedOut,
    Skipped,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counterexample {
    pub failing_input: String,
    pub panic_message: Option<String>,
    pub reproduction_test: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionResult {
    pub function: ChangedFunction,
    pub status: VerificationStatus,
    #[serde(default)]
    pub backend: VerificationBackend,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<GeneratedHarness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterexample: Option<Counterexample>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefuteReport {
    pub schema_version: String,
    pub disclaimer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    pub total_changed_functions: usize,
    pub counterexamples_found: usize,
    pub passed_bounded: usize,
    pub timed_out: usize,
    pub skipped: usize,
    pub errors: usize,
    pub results: Vec<FunctionResult>,
}

impl RefuteReport {
    pub fn from_results(
        base_ref: Option<String>,
        head_ref: Option<String>,
        results: Vec<FunctionResult>,
    ) -> Self {
        let mut counterexamples_found = 0;
        let mut passed_bounded = 0;
        let mut timed_out = 0;
        let mut skipped = 0;
        let mut errors = 0;

        for result in &results {
            match result.status {
                VerificationStatus::CounterexampleFound => counterexamples_found += 1,
                VerificationStatus::PassedBounded => passed_bounded += 1,
                VerificationStatus::TimedOut => timed_out += 1,
                VerificationStatus::Skipped => skipped += 1,
                VerificationStatus::Error => errors += 1,
            }
        }

        Self {
            schema_version: SCHEMA_VERSION.to_string(),
            disclaimer: BOUNDED_DISCLAIMER.to_string(),
            base_ref,
            head_ref,
            seed: None,
            total_changed_functions: results.len(),
            counterexamples_found,
            passed_bounded,
            timed_out,
            skipped,
            errors,
            results,
        }
    }

    pub fn with_seed(mut self, seed: Option<u64>) -> Self {
        self.seed = seed;
        self
    }

    pub fn has_failures(&self) -> bool {
        self.counterexamples_found > 0
    }

    pub fn has_errors_or_timeouts(&self) -> bool {
        self.errors > 0 || self.timed_out > 0
    }
}

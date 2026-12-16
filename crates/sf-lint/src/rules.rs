use crate::config::Config;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) line: usize,
    pub(crate) col: usize,
    pub(crate) message: String,
}

pub(crate) struct SourceFile<'a> {
    pub(crate) path: &'a str,
    pub(crate) text: &'a str,
}

pub(crate) trait Rule {
    fn id(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn check(&self, file: &SourceFile<'_>, config: &Config) -> Vec<Finding>;
}

pub(crate) fn all() -> Vec<Box<dyn Rule>> {
    vec![Box::new(crate::no_comments::NoComments)]
}

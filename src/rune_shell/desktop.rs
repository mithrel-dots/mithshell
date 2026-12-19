//! Desktop widgets below every window.

use std::{collections::HashMap, path::Path};

use super::outputs::Output;
use crate::config::{AppConfig, ShellConfig};

#[derive(Default)]
pub(super) struct Hosts;

impl Hosts {
    pub fn toggle(&mut self, _shell: &ShellConfig) -> &'static str {
        "desktop widgets are not ported yet"
    }

    /// The outputs that get widgets; the others lose theirs.
    pub fn reconcile(
        &mut self,
        _config: &AppConfig,
        _config_path: &Path,
        _outputs: &HashMap<String, Output>,
    ) {
    }
}

use std::path::PathBuf;

pub mod lua;
pub mod project;

pub const DEFAULT_PROJECT_CONFIG_PATH: &str = "./chariot_project.toml";
pub const DEFAULT_LUA_CONFIG_PATH: &str = "./chariot.lua";

pub struct SourceOverride {
    pub name: String,
    pub path: PathBuf,
    pub patched: bool,
    pub prepared: bool,
}

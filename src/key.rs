//! API keys: the environment of the process, then the user's environment in the registry, then a .env file beside the settings.
//! A key lives only in memory. The type has no Debug/Display, so it cannot end up in a log by accident.
use anyhow::{Context, Result, bail};
use reqwest::header::HeaderValue;
use std::path::Path;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{HSTRING, w};

#[derive(Clone)]
pub struct Key(String);

impl Key {
    /// `name`: the variable it is in. `env_file`: where to look for it last; the file may be missing.
    pub fn load(name: &str, env_file: &Path) -> Result<Self> {
        let set = |v: &String| !v.trim().is_empty();
        let found = match std::env::var(name).ok().filter(set).or_else(|| from_registry(name).filter(set)) {
            Some(v) => Some(v),
            None if env_file.exists() => in_file(&crate::prompts::read_text(env_file)?, name).filter(set),
            None => None,
        };
        Self::from(name, &found.with_context(|| format!("缺少 {name}：设置同名环境变量，或写入 {}", env_file.display()))?)
    }

    fn from(name: &str, s: &str) -> Result<Self> {
        let s = s.trim();
        // something else was on the clipboard, or the name of another variable is in the settings
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_graphic()) {
            bail!("{name} 的内容不是有效的 key");
        }
        Ok(Self(s.into()))
    }

    pub fn bearer(&self) -> HeaderValue {
        let mut v = HeaderValue::from_str(&format!("Bearer {}", self.0)).expect("key has invalid characters");
        v.set_sensitive(true);
        v
    }

    /// Read the current raw secret value for display in the config dialog (`.env` first, then process/user env).
    pub fn read_raw(name: &str, env_file: &Path) -> Option<String> {
        let set = |v: &String| !v.trim().is_empty();
        if env_file.exists()
            && let Ok(text) = crate::prompts::read_text(env_file)
            && let Some(v) = in_file(&text, name).filter(set)
        {
            return Some(v);
        }
        std::env::var(name).ok().filter(set).or_else(|| from_registry(name).filter(set))
    }

    /// Persist `name=value` into `.env` (preserving comments and unrelated keys) and update the process environment.
    pub fn write_env(env_file: &Path, name: &str, value: &str) -> Result<()> {
        let key = Self::from(name, value)?;
        let raw = if env_file.exists() { crate::prompts::read_text(env_file)? } else { String::new() };
        let mut lines: Vec<String> = if raw.is_empty() { Vec::new() } else { raw.lines().map(String::from).collect() };
        let new_line = format!("{name}={}", key.0);
        let mut replaced = false;
        for line in &mut lines {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
            if let Some((k, _)) = body.split_once('=')
                && k.trim() == name
            {
                *line = new_line.clone();
                replaced = true;
            }
        }
        if !replaced {
            lines.push(new_line);
        }
        if let Some(parent) = env_file.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = lines.join("\r\n");
        if !out.is_empty() {
            out.push_str("\r\n");
        }
        std::fs::write(env_file, out).with_context(|| format!("无法写入 {}", env_file.display()))?;
        // SAFETY: called on the UI/config save path when updating the user's own API key for hot reload.
        unsafe { std::env::set_var(name, &key.0) };
        Ok(())
    }

    /// Strip the key, and anything that looks like one, from text that came back from outside.
    pub fn redact(&self, s: &str) -> String {
        let s = s.replace(&self.0, "[key]");
        regex::Regex::new(r"sk-[A-Za-z0-9_\-*.]+").unwrap().replace_all(&s, "[key]").into_owned()
    }

    #[cfg(test)]
    pub fn fake(s: &str) -> Self {
        Self(s.into())
    }
}

/// The user's environment as it is now, even if this process started before the variable was set.
fn from_registry(name: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = std::mem::size_of_val(&buf) as u32;
    let kinds = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let rc = unsafe { RegGetValueW(HKEY_CURRENT_USER, w!("Environment"), &HSTRING::from(name), kinds, None, Some(buf.as_mut_ptr().cast()), Some(&mut len)) };
    (rc.0 == 0).then(|| String::from_utf16_lossy(&buf[..(len as usize / 2)]).trim_end_matches('\0').into())
}

/// NAME=value, one to a line. Quotes around the value, `export` and lines that start with # are allowed.
fn in_file(text: &str, name: &str) -> Option<String> {
    let lines = text.lines().map(str::trim).filter(|l| !l.starts_with('#'));
    let (_, v) = lines.filter_map(|l| l.strip_prefix("export ").unwrap_or(l).split_once('=')).filter(|(k, _)| k.trim() == name).last()?;
    let v = v.trim();
    let quoted = ['"', '\''].iter().find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q));
    Some(quoted.unwrap_or(v).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatever_else_was_on_the_clipboard_is_no_key() {
        assert!(Key::from("K", " abc-123\r\n").is_ok_and(|k| k.0 == "abc-123"));
        for s in ["", " ", "粘贴 key", "a b", "a\nb"] {
            let e = Key::from("K", s).err().unwrap().to_string();
            assert!(e.contains('K') && (s.trim().is_empty() || !e.contains(s)), "{e}");
        }
    }

    #[test]
    fn a_file_beside_the_settings_is_enough() {
        let path = std::env::temp_dir().join(format!("fish-skydive-env-{}", std::process::id()));
        let name = "FISH_SKYDIVE_NO_SUCH_KEY";
        let e = Key::load(name, &path).err().unwrap().to_string();
        assert!(e.contains(name) && e.contains("fish-skydive-env-"), "{e}");
        std::fs::write(&path, format!("\u{feff}# {name}=no\r\nOTHER=x\r\nexport {name} = \"abc-1\"\r\n")).unwrap();
        assert_eq!(Key::load(name, &path).ok().unwrap().0, "abc-1");
        std::fs::write(&path, format!("{name}=\n")).unwrap();
        assert!(Key::load(name, &path).is_err(), "the empty line of the example counts as missing");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn write_env_updates_existing_and_preserves_other_lines() {
        let path = std::env::temp_dir().join(format!("fish-skydive-write-env-{}.env", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "# comment\r\nOTHER_KEY=keep-me\r\nTEST_FISH_KEY=old-secret\r\n").unwrap();
        Key::write_env(&path, "TEST_FISH_KEY", "new-secret-999").unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# comment") && saved.contains("OTHER_KEY=keep-me"));
        assert!(saved.contains("TEST_FISH_KEY=new-secret-999") && !saved.contains("old-secret"));
        assert_eq!(Key::read_raw("TEST_FISH_KEY", &path).as_deref(), Some("new-secret-999"));
        Key::write_env(&path, "SECOND_FISH_KEY", "abc-456").unwrap();
        assert_eq!(Key::read_raw("SECOND_FISH_KEY", &path).as_deref(), Some("abc-456"));
        unsafe {
            std::env::remove_var("TEST_FISH_KEY");
            std::env::remove_var("SECOND_FISH_KEY");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn redacts() {
        let k = Key::fake("secret-value");
        assert_eq!(k.redact("a secret-value b sk-proj-Ab_1*** c"), "a [key] b [key] c");
        assert!(!format!("{:?}", k.bearer()).contains("secret"));
    }
}

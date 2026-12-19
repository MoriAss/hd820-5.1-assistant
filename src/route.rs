//! A journal is committed before the first change. Only roles still owned by
//! this session may be restored, including after a partial write or a crash.
use crate::{
    config::{id_valid, read, write},
    Result,
};
use hd820_wasapi::{self as wa, Role};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const JOURNAL: &str = "routing-v4.json";
const ROLES: [Role; 2] = [Role::Console, Role::Multimedia];
pub trait Policy {
    fn get(&self, r: Role) -> Result<String>;
    fn set(&mut self, r: Role, id: &str) -> Result<()>;
}
pub struct System;
impl Policy for System {
    fn get(&self, r: Role) -> Result<String> {
        wa::default_id(r)
            .map(|s| s.to_ascii_lowercase())
            .map_err(|e| e.to_string())
    }
    fn set(&mut self, r: Role, id: &str) -> Result<()> {
        wa::set_default(id, r).map_err(|e| e.to_string())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fence([String; 2]);
impl Fence {
    pub fn read(p: &impl Policy) -> Result<Self> {
        let ids = [p.get(ROLES[0])?, p.get(ROLES[1])?];
        if ids.iter().all(|s| id_valid(s)) {
            Ok(Self(ids))
        } else {
            Err("无法确认当前默认输出".into())
        }
    }
    pub fn check(&self, p: &impl Policy) -> Result<()> {
        if self == &Self::read(p)? {
            Ok(())
        } else {
            Err("默认输出已更改，保留你的选择，停止自动连接".into())
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Journal {
    source: String,
    before: Fence,
    pending: [bool; 2],
}
impl Journal {
    fn save(&self, path: Option<&Path>) -> Result<()> {
        if let Some(path) = path {
            write(
                path,
                &serde_json::to_string(self).map_err(|e| e.to_string())?,
            )?
        }
        Ok(())
    }
    fn apply(&mut self, p: &mut impl Policy, path: Option<&Path>) -> Result<()> {
        let mut expected = self.before.clone();
        for (i, r) in ROLES.into_iter().enumerate() {
            expected.check(p)?;
            if expected.0[i] != self.source {
                // Arm just this role before the system call so a process crash
                // never loses the original routing information.
                self.pending[i] = true;
                self.save(path)?;
                if let Err(e) = expected.check(p) {
                    self.pending[i] = false;
                    self.save(path)?;
                    return Err(e);
                }
                p.set(r, &self.source)?;
                expected.0[i] = self.source.clone();
            }
        }
        expected.check(p)
    }
    fn undo(&mut self, p: &mut impl Policy, path: Option<&Path>) -> Result<()> {
        let mut errors = vec![];
        for (i, r) in ROLES.into_iter().enumerate() {
            let original = &self.before.0[i];
            if !self.pending[i] || original == &self.source {
                continue;
            }
            let mut restore = || -> Result<()> {
                if p.get(r)? == self.source {
                    p.set(r, original)?;
                    if p.get(r)? != *original {
                        return Err(format!("{r:?} 恢复后校验失败"));
                    }
                }
                Ok(())
            };
            if let Err(e) = (restore)() {
                errors.push(e)
            } else {
                self.pending[i] = false;
                if let Err(e) = self.save(path) {
                    errors.push(e)
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("，"))
        }
    }
}
pub fn switch(root: &Path, before: &Fence, source: &str) -> Result<()> {
    let path = root.join(JOURNAL);
    if !id_valid(source) || path.try_exists().map_err(|e| e.to_string())? {
        return Err("虚拟入口无效或有待恢复记录，请先恢复原输出".into());
    }
    let mut save = Journal {
        pending: [false; 2],
        source: source.to_ascii_lowercase(),
        before: before.clone(),
    };
    before.check(&System)?;
    write(
        &path,
        &serde_json::to_string(&save).map_err(|e| e.to_string())?,
    )?;
    if let Err(e) = save.apply(&mut System, Some(&path)) {
        return match restore(root) {
            Ok(_) => Err(e),
            Err(f) => Err(format!("{e}，回退失败，{f}")),
        };
    }
    Ok(())
}
pub fn restore(root: &Path) -> Result<&'static str> {
    let path = root.join(JOURNAL);
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok("没有待恢复的 Rust 路由");
    }
    let mut j: Journal = serde_json::from_str(&read(&path)?).map_err(|e| e.to_string())?;
    if !id_valid(&j.source) || !j.before.0.iter().all(|s| id_valid(s)) {
        return Err("路由记录不完整，已保留文件".into());
    }
    j.undo(&mut System, Some(&path))?;
    std::fs::create_dir_all(root.join("logs")).map_err(|e| e.to_string())?;
    std::fs::rename(path, root.join("logs/routing-v4.last.json")).map_err(|e| e.to_string())?;
    Ok("已检查并恢复助手接管的默认输出")
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake([String; 2], bool);
    impl Policy for Fake {
        fn get(&self, r: Role) -> Result<String> {
            Ok(self.0[r as usize].clone())
        }
        fn set(&mut self, r: Role, id: &str) -> Result<()> {
            if r == Role::Multimedia && self.1 {
                return Err("注入失败".into());
            }
            self.0[r as usize] = id.into();
            Ok(())
        }
    }
    fn id(n: u8) -> String {
        format!("{{0.0.0.00000000}}.{{00000000-0000-0000-0000-{n:012}}}")
    }
    fn sample() -> (Fake, Journal) {
        let p = Fake([id(1), id(2)], false);
        let j = Journal {
            pending: [false; 2],
            before: Fence::read(&p).unwrap(),
            source: id(3),
        };
        (p, j)
    }
    #[test]
    fn partial_failure_can_roll_back() {
        let (mut p, mut j) = sample();
        p.1 = true;
        assert!(j.apply(&mut p, None).is_err());
        assert_eq!(p.0[0], id(3));
        j.undo(&mut p, None).unwrap();
        assert_eq!(p.0, j.before.0)
    }
    #[test]
    fn preserve_headphones_and_cancel_reconnect() {
        let (mut p, mut j) = sample();
        j.apply(&mut p, None).unwrap();
        p.0[0] = id(4);
        j.undo(&mut p, None).unwrap();
        assert_eq!(p.0, [id(4), id(2)]);
        assert!(j.before.check(&p).is_err());
        assert!(j.apply(&mut p, None).is_err());
    }
    #[test]
    fn failed_restore_retries_only_remaining_role() {
        let (mut p, mut j) = sample();
        j.apply(&mut p, None).unwrap();
        p.1 = true;
        assert!(j.undo(&mut p, None).is_err());
        assert_eq!(j.pending, [false, true]);
        p.0[0] = id(3);
        p.1 = false;
        j.undo(&mut p, None).unwrap();
        assert_eq!(p.0, [id(3), id(2)])
    }
}

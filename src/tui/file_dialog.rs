//! 内置文件选择器：给「私钥文件」这类路径字段用，免得手敲绝对路径。
//!
//! 只做一层目录浏览（不搞树形、不搞搜索、不按扩展名过滤）——私钥文件的名字
//! 千奇百怪（`id_ed25519` / `my_server_key.pem` / 无后缀），按扩展名过滤只会
//! 把正确答案滤掉；路径合法与否由表单提交时的 PEM 检查把关，这里管选得快。

use std::path::{Path, PathBuf};

/// 目录里的一项。`is_dir` 决定 Enter 是「进去」还是「选中」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
}

pub struct FileDialog {
    /// 当前所在目录（绝对路径）
    dir: PathBuf,
    /// 目录内容：`..` 不在其中（渲染时按需置顶），目录在前文件在后，各按字母序
    entries: Vec<Entry>,
    /// 焦点行号：0 = `..`（若显示），1.. = entries 的下标 + 1
    sel: usize,
}

impl FileDialog {
    /// 打开选择器。
    ///
    /// `start` 是路径字段的当前值：能定位就用它的父目录（多数时候用户想换
    /// 一个同目录下的文件）；不存在或为空就退回 home。
    pub fn open(start: &str) -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let dir = Path::new(start)
            .parent()
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or(home);
        Self::at(dir)
    }

    /// 测试与复用入口：在指定目录打开。
    pub fn at(dir: PathBuf) -> Self {
        let entries = read_entries(&dir);
        let sel = if dir.parent().is_some() { 1 } else { 0 };
        Self { dir, entries, sel }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 当前焦点指向的条目；`None` 表示焦点在 `..` 上。
    fn entry_at(&self, sel: usize) -> Option<&Entry> {
        let base = if self.dir.parent().is_some() { 1 } else { 0 };
        self.entries.get(sel.checked_sub(base)?)
    }

    pub fn move_sel(&mut self, delta: isize) {
        let total = self.entries.len() + if self.dir.parent().is_some() { 1 } else { 0 };
        self.sel = (self.sel as isize + delta)
            .clamp(0, total.saturating_sub(1) as isize) as usize;
    }

    /// 上一级目录。返回是否移动了（在根目录按无效）。
    pub fn go_up(&mut self) -> bool {
        let Some(parent) = self.dir.parent().map(Path::to_path_buf) else {
            return false;
        };
        // 记住从哪儿下来的，回去时焦点落在原目录这一项上，不然每次都要重新找
        let origin = self.dir.file_name().map(|n| n.to_string_lossy().into_owned());
        self.dir = parent;
        self.entries = read_entries(&self.dir);
        self.sel = match origin {
            Some(name) => self
                .entries
                .iter()
                .position(|e| e.is_dir && e.name == name)
                .map(|i| i + if self.dir.parent().is_some() { 1 } else { 0 })
                .unwrap_or(0),
            None => 0,
        };
        true
    }

    /// Enter：进了目录返回 `None`（选择器保持打开），选中文件返回它的绝对路径。
    pub fn enter(&mut self) -> Option<PathBuf> {
        if self.dir.parent().is_some() && self.sel == 0 {
            self.go_up();
            return None;
        }
        let entry = self.entry_at(self.sel)?;
        // 盘符条目（根目录下列出的 `C:` / `D:` …）不能 join 进当前路径——
        // `C:\`.join("D:") 会变成 `C:\D:` 这种不存在的东西，得整体换根
        let path = if is_drive_name(&entry.name) {
            PathBuf::from(format!("{}\\", entry.name))
        } else {
            self.dir.join(&entry.name)
        };
        if entry.is_dir {
            self.dir = path;
            self.entries = read_entries(&self.dir);
            self.sel = if self.dir.parent().is_some() { 1 } else { 0 };
            None
        } else {
            Some(path)
        }
    }

    /// 渲染用的行：`(文本, 是否目录, 是否焦点行)`。
    pub fn lines(&self) -> Vec<(String, bool, bool)> {
        let mut out = Vec::new();
        if let Some(parent) = self.dir.parent() {
            let _ = parent;
            out.push(("📁 ..".to_string(), true, self.sel == 0));
        }
        for (i, e) in self.entries.iter().enumerate() {
            let base = if self.dir.parent().is_some() { 1 } else { 0 };
            let icon = if e.is_dir { "📁" } else { "📄" };
            out.push((
                format!("{icon} {}", e.name),
                e.is_dir,
                self.sel == i + base,
            ));
        }
        out
    }

    /// 标题：当前目录绝对路径
    pub fn title(&self) -> String {
        self.dir.display().to_string()
    }

    /// 可见窗口内的渲染行（视口滚动）：保证焦点行始终可见。
    ///
    /// 列表短于 `max` 时全量返回；超出时窗口贴着焦点行——
    /// C 盘根目录几百个条目，没有这个就永远看不到下面的东西。
    pub fn window(&self, max: usize) -> Vec<(String, bool, bool)> {
        let all = self.lines();
        if max == 0 || all.len() <= max {
            return all;
        }
        let start = self.sel.saturating_sub(max - 1);
        all[start..start + max].to_vec()
    }
}

/// 读目录并排序：目录在前、文件在后，各自按名称字母序（不区分大小写更贴心，
/// 但 `Vec<Entry>` 排序用 `to_lowercase` 足够）。
fn read_entries(dir: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    // 磁盘根目录（`C:\` 的 parent 是 None）没有 .. 可以上去，
    // 在这里列出全部盘符，否则默认落在 C 盘的用户永远到不了别的盘
    if dir.parent().is_none() {
        out.extend(list_drives());
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    out.extend(
        rd.filter_map(|e| {
            let Ok(e) = e else { return None };
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                || e.path().is_dir(); // 符号链接指向目录也算目录
            Some(Entry {
                name: e.file_name().to_string_lossy().into_owned(),
                is_dir,
            })
        })
        .collect::<Vec<_>>(),
    );
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

/// 盘符条目名是否形如 `C:`（与普通目录名区分开的判定就这一处，enter 用它换根）
fn is_drive_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 2 && b[1] == b':' && b[0].is_ascii_alphabetic()
}

/// 枚举本机可访问的盘符（Windows）。只报 `is_dir()` 为真的，
/// 空光驱这类「存在但读不了」的不列。
#[cfg(windows)]
fn list_drives() -> Vec<Entry> {
    (b'A'..=b'Z')
        .filter_map(|c| {
            let letter = c as char;
            let root = PathBuf::from(format!("{letter}:\\"));
            root.is_dir()
                .then(|| Entry {
                    name: format!("{letter}:"),
                    is_dir: true,
                })
        })
        .collect()
}

/// 非 Windows 没有盘符概念，返回空（Unix 根目录 `/` 的 parent 是 None，
/// 但 `/` 本身就是整棵树，不需要额外的切换条目）。
#[cfg(not(windows))]
fn list_drives() -> Vec<Entry> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mkdir(p: &Path) {
        std::fs::create_dir_all(p).unwrap();
    }

    fn temp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sh0-fd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        mkdir(&d);
        d
    }

    #[test]
    fn directories_sort_before_files() {
        let root = temp_root("sort");
        mkdir(&root.join("zdir"));
        mkdir(&root.join("adir"));
        std::fs::write(root.join("mfile"), "").unwrap();
        std::fs::write(root.join("bfile"), "").unwrap();

        let dlg = FileDialog::at(root.clone());
        let names: Vec<String> = dlg
            .lines()
            .iter()
            .map(|(t, _, _)| {
                t.split_once(' ')
                    .map(|(_, rest)| rest.to_string())
                    .unwrap_or_else(|| t.clone())
            })
            .collect();
        // .. 置顶（root 有父目录），然后目录在前、文件在后，各自按字母序
        assert_eq!(
            names,
            vec!["..", "adir", "zdir", "bfile", "mfile"],
            "目录应排在文件前，各自按字母序"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enter_opens_dir_and_select_returns_file() {
        let root = temp_root("nav");
        mkdir(&root.join("sub"));
        let key = root.join("id_ed25519");
        std::fs::write(&key, "").unwrap();

        let mut dlg = FileDialog::at(root.clone());
        // root 有父目录，所以首行是 ..，焦点初始落在第一个条目 sub 上
        assert!(dlg.enter().is_none(), "进目录不应返回路径");
        assert_eq!(dlg.dir(), root.join("sub"));

        // 从 sub 里 .. 回去
        assert!(dlg.go_up());
        assert_eq!(dlg.dir(), root);

        // 选中文件：先找到它
        let pos = dlg
            .lines()
            .iter()
            .position(|(t, _, _)| t.ends_with("id_ed25519"))
            .unwrap();
        while dlg.sel != pos {
            dlg.move_sel(1);
        }
        assert_eq!(dlg.enter(), Some(key), "选中文件应返回绝对路径");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn move_sel_clamps_at_bounds() {
        let root = temp_root("clamp");
        std::fs::write(root.join("a"), "").unwrap();
        let mut dlg = FileDialog::at(root.clone());
        // 有父目录时首行是 ..，初始焦点在第一个条目上
        let top = dlg.sel;
        assert!(top >= 1, "非根目录初始焦点应跳过 .. 行");
        dlg.move_sel(-5);
        assert_eq!(dlg.sel, 0, "顶部再往上应夹在 0（.. 行），不能越界");
        dlg.move_sel(50);
        dlg.move_sel(50);
        dlg.move_sel(1);
        assert!(dlg.sel < 10, "底部不应越界");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn open_uses_parent_of_existing_path() {
        let root = temp_root("start");
        let key = root.join("k.pem");
        std::fs::write(&key, "").unwrap();
        let dlg = FileDialog::open(&key.display().to_string());
        assert_eq!(dlg.dir(), root, "应从已填路径的父目录开始");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 磁盘根目录应列出全部盘符，Enter 换根（Windows 盘符语义）
    #[cfg(windows)]
    #[test]
    fn drive_root_lists_drives_and_enter_switches() {
        let dlg = FileDialog::at(PathBuf::from("C:\\"));
        let names: Vec<String> = dlg
            .lines()
            .into_iter()
            .map(|(t, _, _)| {
                t.split_once(' ').map(|(_, r)| r.to_string()).unwrap_or(t)
            })
            .collect();
        assert!(
            names.iter().any(|n| *n == "C:"),
            "C 盘根目录应含 C: 盘符条目，实际 {names:?}"
        );

        // 焦点移到 C: 上 Enter——已在本盘，等于重进 C:\，不应返回文件路径
        let c_pos = dlg
            .lines()
            .iter()
            .position(|(t, _, _)| t.ends_with(" C:") || t == "📁 C:")
            .unwrap();
        let mut dlg = dlg;
        while dlg.sel != c_pos {
            dlg.move_sel(1);
        }
        assert!(dlg.enter().is_none(), "选盘符是进目录，不返回路径");
        assert_eq!(dlg.dir(), PathBuf::from("C:\\"), "进入 C: 后应落在 C:\\");
    }

    /// 盘符判定：两字符、字母+冒号，别把普通目录当成盘
    #[test]
    fn drive_name_matches_only_letter_colon() {
        assert!(is_drive_name("C:"));
        assert!(is_drive_name("z:"));
        assert!(!is_drive_name("CC"));
        assert!(!is_drive_name("1:"));
        assert!(!is_drive_name("sub"));
        assert!(!is_drive_name(":"));
    }

    /// 视口滚动：焦点行始终在窗口内
    #[test]
    fn window_keeps_selection_visible() {
        let root = temp_root("win");
        for i in 0..30 {
            std::fs::write(root.join(format!("f{i:02}")), "").unwrap();
        }
        let mut dlg = FileDialog::at(root.clone());
        let max = 5;
        dlg.move_sel(20);
        let win = dlg.window(max);
        assert_eq!(win.len(), max, "窗口应截到 max 行");
        assert!(win.iter().any(|(_, _, focused)| *focused), "焦点行应在窗口内");
        // 窗口应是最后 5 行中包含焦点的那段
        let last_name = win.last().unwrap().0.clone();
        assert!(last_name.ends_with("f20") || win.iter().any(|(t, _, _)| t.ends_with("f20")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 短列表不截断
    #[test]
    fn window_short_list_unchanged() {
        let root = temp_root("win2");
        std::fs::write(root.join("only"), "").unwrap();
        let dlg = FileDialog::at(root.clone());
        let all = dlg.lines();
        assert_eq!(dlg.window(50), all, "列表短于窗口时不该有任何变化");
        let _ = std::fs::remove_dir_all(&root);
    }
}

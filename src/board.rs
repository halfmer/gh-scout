//! 从 Git 文件路径核对设计文件。文件名能证明文件存在，不能证明设计已完成。
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardPair {
    pub format: String,
    pub schematic_url: String,
    pub pcb_url: String,
}

#[derive(Debug, Clone, Default)]
pub struct BoardFiles {
    pub pairs: Vec<BoardPair>,
    pub truncated: bool,
}

fn blob_url(full_name: &str, path: &str) -> String {
    let mut url = reqwest::Url::parse("https://github.com/").expect("GitHub URL");
    url.path_segments_mut()
        .expect("hierarchical URL")
        .extend(full_name.split('/'))
        .extend(["blob", "HEAD"])
        .extend(path.split('/'));
    url.into()
}

impl BoardFiles {
    /// 按目录、格式和主文件名配对。Altium 常用多张不同名的 SchDoc，
    /// 仅当目录内只有一块 PcbDoc 且有工程文件时才允许用另一张图纸作入口。
    pub fn from_paths<'a>(
        full_name: &str,
        paths: impl IntoIterator<Item = &'a str>,
        truncated: bool,
    ) -> Self {
        let mut dirs = BTreeMap::<&str, BTreeMap<(String, String), &str>>::new();
        for path in paths {
            let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
            let Some((stem, ext)) = file.rsplit_once('.') else {
                continue;
            };
            let ext = ext.to_ascii_lowercase();
            if !matches!(
                ext.as_str(),
                "kicad_sch" | "kicad_pcb" | "sch" | "brd" | "schdoc" | "pcbdoc" | "prjpcb"
            ) || stem.is_empty()
                || stem.starts_with('~')
                || path.chars().any(char::is_control)
                || path.split('/').any(|s| matches!(s, "" | "." | ".."))
            {
                continue;
            }
            dirs.entry(dir)
                .or_default()
                .insert((ext, stem.to_ascii_lowercase()), path);
        }
        let mut pairs = Vec::new();
        for files in dirs.values() {
            let count = |ext: &str| files.keys().filter(|(e, _)| e == ext).count();
            let altium_sheet = if !truncated && count("pcbdoc") == 1 && count("prjpcb") == 1 {
                files
                    .iter()
                    .find(|((e, _), _)| e == "schdoc")
                    .map(|(_, &path)| path)
            } else {
                None
            };
            for ((ext, stem), &pcb) in files {
                let sibling =
                    |extension: &str| files.get(&(extension.to_owned(), stem.clone())).copied();
                let (format, schematic) = match ext.as_str() {
                    "kicad_pcb" => ("KiCad", sibling("kicad_sch").or_else(|| sibling("sch"))),
                    "brd" => ("EAGLE", sibling("sch")),
                    "pcbdoc" => ("Altium", sibling("schdoc").or(altium_sheet)),
                    _ => continue,
                };
                if let Some(schematic) = schematic {
                    pairs.push(BoardPair {
                        format: format.to_owned(),
                        schematic_url: blob_url(full_name, schematic),
                        pcb_url: blob_url(full_name, pcb),
                    });
                }
            }
        }
        Self { pairs, truncated }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_stay_within_one_design_and_links_are_encoded() {
        let files = BoardFiles::from_paths(
            "org/repo",
            [
                "hw/#1 A.kicad_sch",
                "hw/#1 A.kicad_pcb",
                "old/a.sch",
                "old/a.kicad_pcb",
                "v1/b.sch",
                "v2/b.brd",
                "a.SchDoc",
                "b.PcbDoc",
                "c.pdf",
                "c.kicad_pcb",
                "d.kicad_sch",
                "d.brd",
                "e.sch",
                "e.brd",
                "f.sch",
                "g.kicad_pcb",
            ],
            false,
        );
        assert_eq!(files.pairs.len(), 3);
        assert!(files
            .pairs
            .iter()
            .any(|p| p.pcb_url == "https://github.com/org/repo/blob/HEAD/hw/%231%20A.kicad_pcb"));
    }

    #[test]
    fn multisheet_altium_needs_unambiguous_project() {
        let paths = ["test.PrjPcb", "power.SchDoc", "io.SchDoc", "board.PcbDoc"];
        assert_eq!(BoardFiles::from_paths("o/r", paths, false).pairs.len(), 1);
        assert!(BoardFiles::from_paths("o/r", paths, true).pairs.is_empty());
        assert!(
            BoardFiles::from_paths("o/r", paths.into_iter().chain(["v2.PcbDoc"]), false)
                .pairs
                .is_empty()
        );
    }
}

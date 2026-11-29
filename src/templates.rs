use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::config::config_dir;
use crate::fs_listing::NatKey;
use crate::i18n;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum NewFileKind {
    Txt,
    Md,
    Docx,
    Xlsx,
    Pptx,
}

impl NewFileKind {
    pub(crate) const ALL: [Self; 5] = [Self::Txt, Self::Md, Self::Docx, Self::Xlsx, Self::Pptx];

    pub(crate) fn ext(self) -> &'static str {
        match self {
            Self::Txt => "txt",
            Self::Md => "md",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        let s = i18n::s();
        match self {
            Self::Txt => s.new_text_doc,
            Self::Md => s.new_markdown_doc,
            Self::Docx => s.new_word_doc,
            Self::Xlsx => s.new_excel_doc,
            Self::Pptx => s.new_ppt_doc,
        }
    }

    pub(crate) fn default_stem(self) -> &'static str {
        let s = i18n::s();
        match self {
            Self::Txt => s.untitled_text,
            Self::Md => s.untitled_markdown,
            Self::Docx => s.untitled_word,
            Self::Xlsx => s.untitled_excel,
            Self::Pptx => s.untitled_ppt,
        }
    }

    pub(crate) fn bytes(self) -> &'static [u8] {
        match self {
            Self::Txt | Self::Md => b"",
            Self::Docx => include_bytes!("../assets/templates/blank.docx"),
            Self::Xlsx => include_bytes!("../assets/templates/blank.xlsx"),
            Self::Pptx => include_bytes!("../assets/templates/blank.pptx"),
        }
    }
}

pub(crate) struct UserTemplate {
    pub(crate) label: String,
    pub(crate) path: PathBuf,
}

pub(crate) fn user_templates_dir() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("templates"))
}

pub(crate) fn ensure_user_templates_dir() -> Option<PathBuf> {
    let dir = user_templates_dir()?;
    fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

pub(crate) fn discover_user_templates() -> Vec<UserTemplate> {
    let Some(entries) = user_templates_dir().and_then(|dir| fs::read_dir(dir).ok()) else {
        return Vec::new();
    };
    let mut templates: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(b".") || !entry.file_type().ok()?.is_file() {
                return None;
            }
            // Finder can hide regular files without a leading dot.
            #[cfg(target_os = "macos")]
            {
                use std::os::macos::fs::MetadataExt;
                if entry.metadata().ok()?.st_flags() & libc::UF_HIDDEN != 0 {
                    return None;
                }
            }
            Some(UserTemplate {
                label: name.to_string_lossy().into_owned(),
                path: entry.path(),
            })
        })
        .collect();
    templates.sort_by_cached_key(|template| NatKey::new(&template.label));
    templates
}

fn template_paths<'a>(
    dir: &'a Path,
    stem: &'a OsStr,
    ext: Option<&'a OsStr>,
) -> impl Iterator<Item = PathBuf> + 'a {
    (1..).map(move |n| {
        let mut name = OsString::from(stem);
        if n > 1 {
            name.push(format!(" ({n})"));
        }
        if let Some(ext) = ext {
            name.push(".");
            name.push(ext);
        }
        dir.join(name)
    })
}

pub(crate) fn unique_template_path(dir: &Path, stem: &str, ext: Option<&str>) -> PathBuf {
    template_paths(dir, OsStr::new(stem), ext.map(OsStr::new))
        .find(|path| fs::symlink_metadata(path).is_err())
        .expect("there is always an unused suffix")
}

fn open_new(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn finish_write(
    path: PathBuf,
    mut file: File,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<PathBuf> {
    if let Err(err) = write(&mut file) {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(err);
    }
    Ok(path)
}

pub(crate) fn create_file_from_bytes(
    dir: &Path,
    stem: &str,
    ext: Option<&str>,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    loop {
        let path = unique_template_path(dir, stem, ext);
        match open_new(&path) {
            Ok(file) => return finish_write(path, file, |file| file.write_all(bytes)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

pub(crate) fn create_file_from_user_template(dir: &Path, template: &Path) -> io::Result<PathBuf> {
    let name = Path::new(template.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let stem = name.file_stem().ok_or(io::ErrorKind::InvalidInput)?;
    let mut source = File::open(template)?;
    for path in template_paths(dir, stem, name.extension()) {
        match open_new(&path) {
            Ok(file) => {
                return finish_write(path, file, |file| io::copy(&mut source, file).map(|_| ()))
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    unreachable!("there is always an unused suffix")
}

pub(crate) fn custom_filename_error(name: &str) -> Option<&'static str> {
    let s = i18n::s();
    if name.is_empty() {
        Some(s.new_custom_file_empty)
    } else if name.contains('/') {
        Some(s.name_no_slash)
    } else if name.contains(':') {
        Some(s.name_no_colon)
    } else if matches!(name, "." | "..") || name.contains('\0') {
        Some(s.name_reserved)
    } else if name.len() > 255 {
        Some(s.name_too_long)
    } else {
        None
    }
}

pub(crate) fn create_custom_file(dir: &Path, raw_name: &str) -> io::Result<PathBuf> {
    if let Some(err) = custom_filename_error(raw_name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, err));
    }
    let path = dir.join(raw_name);
    let bytes = path
        .extension()
        .and_then(OsStr::to_str)
        .and_then(|ext| {
            NewFileKind::ALL
                .into_iter()
                .find(|kind| ext.eq_ignore_ascii_case(kind.ext()))
        })
        .map_or(b"".as_slice(), NewFileKind::bytes);
    let file = open_new(&path)?;
    finish_write(path, file, |file| file.write_all(bytes))
}

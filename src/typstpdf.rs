//! Compile a Typst document (e.g. from ExportTypst) to PDF in process with the typst library.
//!
//! Everything the document needs is built in, so no files, network or system fonts are used:
//! - the document source is held in memory
//! - fonts: IFAOGrec.ttf and IFAOGrecBold.ttf
//! - the @preview packages imported by the ExportTypst template (vendored in typst-packages/)

use std::sync::OnceLock;

use typst::diag::{FileError, FileResult, SourceDiagnostic};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World, WorldExt};
use typst_kit::files::{FileLoader, FileStore};
use typst_kit::fonts::FontStore;
use typst_layout::PagedDocument;

use crate::{IFAOGREC_BOLD_TTF, IFAOGREC_TTF};

/// Package files imported by the ExportTypst template: (namespace, name, version, path, contents).
/// Add files here if the template imports other packages.
const PACKAGE_FILES: &[(&str, &str, &str, &str, &[u8])] = &[
    (
        "preview",
        "cuti",
        "0.4.0",
        "typst.toml",
        include_bytes!("../typst-packages/preview/cuti/0.4.0/typst.toml"),
    ),
    (
        "preview",
        "cuti",
        "0.4.0",
        "lib.typ",
        include_bytes!("../typst-packages/preview/cuti/0.4.0/lib.typ"),
    ),
    (
        "preview",
        "marge",
        "0.1.0",
        "typst.toml",
        include_bytes!("../typst-packages/preview/marge/0.1.0/typst.toml"),
    ),
    (
        "preview",
        "marge",
        "0.1.0",
        "src/lib.typ",
        include_bytes!("../typst-packages/preview/marge/0.1.0/src/lib.typ"),
    ),
    (
        "preview",
        "marge",
        "0.1.0",
        "src/resolve.typ",
        include_bytes!("../typst-packages/preview/marge/0.1.0/src/resolve.typ"),
    ),
    (
        "preview",
        "marge",
        "0.1.0",
        "src/sidenote.typ",
        include_bytes!("../typst-packages/preview/marge/0.1.0/src/sidenote.typ"),
    ),
    (
        "preview",
        "marge",
        "0.1.0",
        "src/validate.typ",
        include_bytes!("../typst-packages/preview/marge/0.1.0/src/validate.typ"),
    ),
];

fn library() -> &'static LazyHash<Library> {
    static LIBRARY: OnceLock<LazyHash<Library>> = OnceLock::new();
    LIBRARY.get_or_init(|| LazyHash::new(Library::default()))
}

fn fonts() -> &'static FontStore {
    static FONTS: OnceLock<FontStore> = OnceLock::new();
    FONTS.get_or_init(|| {
        let mut store = FontStore::new();
        for data in [IFAOGREC_TTF, IFAOGREC_BOLD_TTF] {
            store.extend(Font::iter(Bytes::new(data)).map(|font| {
                let info = font.info().clone();
                (font, info)
            }));
        }
        store
    })
}

/// Serves the in-memory main file and the vendored package files
struct Loader {
    main_id: FileId,
    main: Bytes,
}

impl FileLoader for Loader {
    fn load(&self, id: FileId) -> FileResult<Bytes> {
        if id == self.main_id {
            return Ok(self.main.clone());
        }
        let path = id.vpath().get_without_slash();
        if let VirtualRoot::Package(spec) = id.root() {
            let version = spec.version.to_string();
            if let Some((.., data)) = PACKAGE_FILES.iter().find(|(ns, name, v, p, _)| {
                spec.namespace == *ns && spec.name == *name && version == *v && path == *p
            }) {
                return Ok(Bytes::new(*data));
            }
        }
        Err(FileError::NotFound(path.into()))
    }
}

struct PdfWorld {
    main: FileId,
    files: FileStore<Loader>,
}

impl World for PdfWorld {
    fn library(&self) -> &LazyHash<Library> {
        library()
    }
    fn book(&self) -> &LazyHash<FontBook> {
        fonts().book()
    }
    fn main(&self) -> FileId {
        self.main
    }
    fn source(&self, id: FileId) -> FileResult<Source> {
        self.files.source(id)
    }
    fn file(&self, id: FileId) -> FileResult<Bytes> {
        self.files.file(id)
    }
    fn font(&self, index: usize) -> Option<Font> {
        fonts().font(index)
    }
    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        None
    }
}

impl PdfWorld {
    fn new(typst_source: &str) -> Self {
        let main = RootedPath::new(VirtualRoot::Project, VirtualPath::new("doc.typ").unwrap()).intern();
        let loader = Loader {
            main_id: main,
            main: Bytes::from_string(typst_source.to_string()),
        };
        PdfWorld {
            main,
            files: FileStore::new(loader),
        }
    }

    /// "line N: message" for a compile error
    fn describe(&self, diag: &SourceDiagnostic) -> String {
        let line = diag.span.id().and_then(|id| {
            let source = self.source(id).ok()?;
            let range = self.range(diag.span)?;
            source.lines().byte_to_line(range.start).map(|l| l + 1)
        });
        match line {
            Some(l) => format!("line {}: {}", l, diag.message),
            None => diag.message.to_string(),
        }
    }
}

/// Compile Typst source to PDF bytes. Errors are returned as "line N: message" strings.
pub fn typst_to_pdf(typst_source: &str) -> Result<Vec<u8>, String> {
    let world = PdfWorld::new(typst_source);
    let document = typst::compile::<PagedDocument>(&world)
        .output
        .map_err(|errors| {
            errors
                .iter()
                .map(|e| world.describe(e))
                .collect::<Vec<_>>()
                .join("\n")
        })?;
    typst_pdf::pdf(&document, &typst_pdf::PdfOptions::default()).map_err(|errors| {
        errors
            .iter()
            .map(|e| world.describe(e))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

use std::path::PathBuf;

/// Expands the inputs: files are kept as given, directories are walked recursively for files
/// whose extension names a known image format, and archives named explicitly expand to their
/// images. The result is naturally sorted and deduplicated.
pub fn collect(inputs: &[String]) -> Vec<PathBuf> {
    let inputs: Vec<PathBuf> = inputs.iter().map(PathBuf::from).collect();
    let listing = iv_pipeline::batch::list(&inputs, true, None);
    for (path, error) in &listing.errors {
        eprintln!("{}: {error}", path.display());
    }
    listing.found.into_iter().map(|f| f.path).collect()
}

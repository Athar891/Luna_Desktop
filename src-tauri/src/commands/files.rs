use crate::commands::actions::expand_tilde;
use crate::commands::permissions;
use crate::db::DbState;
use crate::files::{self, FolderListing};
use tauri::State;

#[tauri::command]
pub fn list_directory(
    db: State<DbState>,
    scope: String,
    rel_path: Vec<String>,
    sort_field: String,
    sort_dir: String,
) -> Result<FolderListing, String> {
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        if !permissions::is_granted(&conn, "files", &scope)? {
            return Err("Permission not granted for this folder".into());
        }
    }

    let mut path = expand_tilde(&scope);
    for seg in &rel_path {
        path.push(seg);
    }
    files::list_directory(&path, &sort_field, &sort_dir)
}

//! The right-click menu and the menu bar: every command, with its shortcut, as native menus.
//! The menu bar is hidden until asked for (Ctrl+M, or its item in the right-click menu).

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CheckMenuItem, CreateMenu, CreatePopupMenu, DestroyMenu, EnableMenuItem, GetMenuItemCount,
    GetMenuItemID, HMENU, MENU_ITEM_FLAGS, MF_BYCOMMAND, MF_CHECKED, MF_ENABLED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
};
use windows::core::PCWSTR;

use super::wide;
use crate::commands::Command;
use crate::i18n::Strings;
use crate::keymap::Keymap;

/// Right-click menu layout: commands in groups; `None` is a separator.
const ITEMS: &[Option<Command>] = &[
    Some(Command::FileOpen),
    Some(Command::FileSave),
    Some(Command::FileSaveAs),
    Some(Command::FileFixExtension),
    Some(Command::FileBatchConvert),
    Some(Command::FileConvert),
    None,
    Some(Command::EditCopyImage),
    Some(Command::FileCopyFile),
    Some(Command::FileCopyPath),
    Some(Command::FileShowInFolder),
    Some(Command::FileDelete),
    None,
    Some(Command::NavNext),
    Some(Command::NavPrev),
    Some(Command::NavFirst),
    Some(Command::NavLast),
    None,
    Some(Command::AnimPlayPause),
    Some(Command::AnimNextFrame),
    Some(Command::AnimPrevFrame),
    None,
    Some(Command::EditRotateCw),
    Some(Command::EditRotateCcw),
    Some(Command::EditFlipH),
    Some(Command::EditFlipV),
    Some(Command::EditCrop),
    Some(Command::EditUndo),
    Some(Command::EditRedo),
    None,
    Some(Command::ViewFit),
    Some(Command::ViewActualSize),
    Some(Command::ViewZoomIn),
    Some(Command::ViewZoomOut),
    Some(Command::ViewToggleFullscreen),
    Some(Command::ViewToggleSpread),
    Some(Command::ViewToggleDirection),
    Some(Command::ViewToggleMenuBar),
    Some(Command::ViewToggleHud),
    Some(Command::ViewToggleMetadata),
    None,
    Some(Command::ViewToggleEditPanel),
    Some(Command::AppSettings),
    Some(Command::AppHelp),
    Some(Command::AppAbout),
    None,
    Some(Command::AppQuit),
];

/// A menu bar title in the current language (with its `&` letter for Alt).
type Title = fn(&Strings) -> &'static str;

/// Menu bar layout: titles, each with its commands in groups (`None` is a separator).
const BAR: &[(Title, &[Option<Command>])] = &[
    (
        |s| s.menu_file,
        &[
            Some(Command::FileOpen),
            Some(Command::FileSave),
            Some(Command::FileSaveAs),
            Some(Command::FileFixExtension),
            Some(Command::FileBatchConvert),
            Some(Command::FileConvert),
            None,
            Some(Command::FileCopyFile),
            Some(Command::FileCopyPath),
            Some(Command::FileShowInFolder),
            Some(Command::FileDelete),
            None,
            Some(Command::AppSettings),
            None,
            Some(Command::AppQuit),
        ],
    ),
    (
        |s| s.menu_edit,
        &[
            Some(Command::EditCopyImage),
            None,
            Some(Command::EditUndo),
            Some(Command::EditRedo),
            None,
            Some(Command::EditRotateCw),
            Some(Command::EditRotateCcw),
            Some(Command::EditFlipH),
            Some(Command::EditFlipV),
            Some(Command::EditCrop),
            None,
            Some(Command::ViewToggleEditPanel),
        ],
    ),
    (
        |s| s.menu_view,
        &[
            Some(Command::ViewFit),
            Some(Command::ViewActualSize),
            Some(Command::ViewZoomIn),
            Some(Command::ViewZoomOut),
            None,
            Some(Command::ViewToggleFullscreen),
            Some(Command::ViewToggleSpread),
            Some(Command::ViewToggleDirection),
            None,
            Some(Command::ViewToggleMenuBar),
            Some(Command::ViewToggleHud),
            None,
            Some(Command::ViewToggleMetadata),
        ],
    ),
    (|s| s.menu_go, &[Some(Command::NavNext), Some(Command::NavPrev), Some(Command::NavFirst), Some(Command::NavLast)]),
    (|s| s.menu_animation, &[Some(Command::AnimPlayPause), Some(Command::AnimNextFrame), Some(Command::AnimPrevFrame)]),
    (|s| s.menu_help, &[Some(Command::AppHelp), Some(Command::AppAbout)]),
];

/// What the menus show as checked or unavailable.
pub struct MenuState {
    pub fullscreen: bool,
    pub spread: Option<bool>,
    pub panel_open: bool,
    pub settings_open: bool,
    pub batch_open: bool,
    /// The image info window is open.
    pub meta_open: bool,
    pub menu_bar: bool,
    /// The floating toolbar is toggled on (Tab).
    pub hud: bool,
    pub has_image: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub edited: bool,
    pub has_selection: bool,
    /// There is somewhere to step to: a folder or archive with more than one image is open, or
    /// one with any image when stepping past its end goes on to the next folder.
    pub can_navigate: bool,
    /// An image is current (its path can be copied or shown in Explorer).
    pub has_path: bool,
    /// The current image is a file of its own on disk, not a page inside an archive (it can be
    /// deleted or copied as a file).
    pub on_disk: bool,
    /// The current image is fully decoded (it can be copied as pixels).
    pub loaded: bool,
    /// An animation is on screen (it can be paused and stepped through frame by frame).
    pub animated: bool,
}

/// Menu id of a command (ids start at 1; 0 means "nothing chosen").
fn id_of(cmd: Command) -> usize {
    Command::ALL.iter().position(|c| *c == cmd).expect("every command is in ALL") + 1
}

/// The command a menu id stands for (a `WM_COMMAND` from the menu bar).
pub fn command_of(id: usize) -> Option<Command> {
    Command::ALL.get(id.checked_sub(1)?).copied()
}

fn checked(cmd: Command, s: &MenuState) -> bool {
    match cmd {
        Command::ViewToggleFullscreen => s.fullscreen,
        Command::ViewToggleSpread => s.spread.is_some(),
        Command::ViewToggleDirection => s.spread == Some(true),
        Command::ViewToggleEditPanel => s.panel_open,
        Command::ViewToggleMenuBar => s.menu_bar,
        Command::ViewToggleHud => s.hud,
        Command::AppSettings => s.settings_open,
        Command::FileBatchConvert => s.batch_open,
        Command::ViewToggleMetadata => s.meta_open,
        _ => false,
    }
}

fn enabled(cmd: Command, s: &MenuState) -> bool {
    match cmd {
        Command::FileSave => s.edited,
        Command::FileSaveAs
        | Command::FileFixExtension
        | Command::FileConvert
        | Command::EditRotateCw
        | Command::EditRotateCcw
        | Command::EditFlipH
        | Command::EditFlipV
        | Command::ViewFit
        | Command::ViewActualSize
        | Command::ViewZoomIn
        | Command::ViewZoomOut => s.has_image,
        Command::EditCrop => s.has_selection,
        Command::EditUndo => s.can_undo,
        Command::EditRedo => s.can_redo,
        Command::ViewToggleDirection => s.spread.is_some(),
        Command::NavNext | Command::NavPrev | Command::NavFirst | Command::NavLast => s.can_navigate,
        Command::FileCopyPath | Command::FileShowInFolder => s.has_path,
        Command::FileDelete | Command::FileCopyFile => s.on_disk,
        Command::EditCopyImage => s.loaded,
        Command::AnimPlayPause | Command::AnimNextFrame | Command::AnimPrevFrame => s.animated,
        _ => true,
    }
}

fn flags_for(cmd: Command, s: &MenuState) -> MENU_ITEM_FLAGS {
    let mut f = MF_STRING;
    if checked(cmd, s) {
        f |= MF_CHECKED;
    }
    if !enabled(cmd, s) {
        f |= MF_GRAYED;
    }
    f
}

/// Appends `items` to `menu`, each with its first shortcut after a tab.
unsafe fn append(menu: HMENU, items: &[Option<Command>], keymap: &Keymap, strings: &Strings, state: &MenuState) {
    for item in items {
        match item {
            Some(cmd) => {
                let label = strings.command(*cmd);
                let text = match keymap.chord_for(*cmd) {
                    Some(chord) => format!("{label}\t{chord}"),
                    None => label.to_string(),
                };
                let w = wide(&text);
                unsafe {
                    let _ = AppendMenuW(menu, flags_for(*cmd, state), id_of(*cmd), PCWSTR(w.as_ptr()));
                }
            }
            None => unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            },
        }
    }
}

/// Shows the right-click menu at screen point `at` and returns the chosen command.
pub fn show(owner: HWND, at: (i32, i32), keymap: &Keymap, strings: &Strings, state: &MenuState) -> Option<Command> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        append(menu, ITEMS, keymap, strings, state);
        // without this the menu does not close when clicking elsewhere
        let _ = SetForegroundWindow(owner);
        let chosen = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, at.0, at.1, owner, None).0 as usize;
        let _ = DestroyMenu(menu);
        command_of(chosen)
    }
}

/// Builds the menu bar in the language of `strings`. Its items are brought up to date with
/// [`update`] each time one of its menus opens; choosing one sends `WM_COMMAND` with the id
/// [`command_of`] turns back into the command.
pub fn bar(keymap: &Keymap, strings: &Strings, state: &MenuState) -> Option<HMENU> {
    unsafe {
        let bar = CreateMenu().ok()?;
        for (title, items) in BAR {
            let Ok(popup) = CreatePopupMenu() else {
                let _ = DestroyMenu(bar);
                return None;
            };
            append(popup, items, keymap, strings, state);
            let w = wide(title(strings));
            // the bar owns the popup from here on: destroying the bar destroys it
            let _ = AppendMenuW(bar, MF_POPUP, popup.0 as usize, PCWSTR(w.as_ptr()));
        }
        Some(bar)
    }
}

/// `WM_INITMENUPOPUP`: checks and greys the items of `menu` (one of the bar's menus) for `state`.
pub fn update(menu: HMENU, state: &MenuState) {
    unsafe {
        for i in 0..GetMenuItemCount(Some(menu)).max(0) {
            let id = GetMenuItemID(menu, i);
            let Some(cmd) = usize::try_from(id).ok().and_then(command_of) else { continue };
            let enable = if enabled(cmd, state) { MF_ENABLED } else { MF_GRAYED };
            let _ = EnableMenuItem(menu, id, MF_BYCOMMAND | enable);
            let check = if checked(cmd, state) { MF_CHECKED } else { MF_UNCHECKED };
            CheckMenuItem(menu, id, (MF_BYCOMMAND | check).0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Esc and the scroll steps are keys for what is on screen, not menu items.
    fn in_menus(cmd: Command) -> bool {
        !matches!(cmd, Command::Escape | Command::ViewScrollUp | Command::ViewScrollDown)
    }

    fn assert_lists_every_command_once(listed: &[Command], what: &str) {
        let unique: std::collections::HashSet<_> = listed.iter().collect();
        assert_eq!(unique.len(), listed.len(), "a command is listed twice in the {what}");
        for cmd in Command::ALL {
            assert_eq!(listed.contains(&cmd), in_menus(cmd), "{cmd:?} in the {what}");
        }
    }

    fn state(animated: bool, menu_bar: bool) -> MenuState {
        MenuState {
            fullscreen: false,
            spread: None,
            panel_open: false,
            settings_open: false,
            batch_open: false,
            meta_open: animated,
            menu_bar,
            hud: animated,
            has_image: true,
            can_undo: false,
            can_redo: false,
            edited: false,
            has_selection: false,
            can_navigate: true,
            has_path: true,
            on_disk: true,
            loaded: true,
            animated,
        }
    }

    #[test]
    fn ids_map_back_to_commands_and_every_command_but_keys_only_ones_is_listed_once() {
        for cmd in Command::ALL {
            assert_eq!(command_of(id_of(cmd)), Some(cmd));
        }
        assert_eq!(command_of(0), None, "0 is nothing chosen");
        assert_eq!(command_of(Command::ALL.len() + 1), None);
        let listed: Vec<Command> = ITEMS.iter().flatten().copied().collect();
        assert_lists_every_command_once(&listed, "right-click menu");
        let in_bar: Vec<Command> = BAR.iter().flat_map(|(_, items)| items.iter().flatten().copied()).collect();
        assert_lists_every_command_once(&in_bar, "menu bar");
    }

    #[test]
    fn frame_commands_need_an_animation_and_the_menu_bar_item_shows_its_state() {
        for cmd in [Command::AnimPlayPause, Command::AnimNextFrame, Command::AnimPrevFrame] {
            assert!(!enabled(cmd, &state(false, false)), "{cmd:?} on a still image");
            assert!(enabled(cmd, &state(true, false)), "{cmd:?} on an animation");
        }
        assert!(checked(Command::ViewToggleMenuBar, &state(false, true)));
        assert!(!checked(Command::ViewToggleMenuBar, &state(false, false)));
        assert!(checked(Command::ViewToggleHud, &state(true, false)));
        assert!(!checked(Command::ViewToggleHud, &state(false, false)));
        assert!(checked(Command::ViewToggleMetadata, &state(true, false)));
        assert!(!checked(Command::ViewToggleMetadata, &state(false, false)));
    }

    #[test]
    fn the_menu_bar_is_built_and_updated_in_both_languages() {
        let keymap = Keymap::defaults();
        for strings in [&crate::i18n::KO, &crate::i18n::EN] {
            let bar = bar(&keymap, strings, &state(false, true)).expect("menu bar");
            unsafe {
                assert_eq!(GetMenuItemCount(Some(bar)), BAR.len() as i32);
                let animation = BAR.iter().position(|(t, _)| t(strings) == strings.menu_animation).unwrap();
                let popup = windows::Win32::UI::WindowsAndMessaging::GetSubMenu(bar, animation as i32);
                let next = id_of(Command::AnimNextFrame) as u32;
                let grey =
                    |m| windows::Win32::UI::WindowsAndMessaging::GetMenuState(m, next, MF_BYCOMMAND) & MF_GRAYED.0 != 0;
                assert!(grey(popup), "built for a still image");
                update(popup, &state(true, true));
                assert!(!grey(popup), "an animation came up");
                update(popup, &state(false, true));
                assert!(grey(popup), "and went");
                let _ = DestroyMenu(bar);
            }
        }
    }
}

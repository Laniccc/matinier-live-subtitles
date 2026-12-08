use super::{CredentialError, Secret};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputMode {
    Setup,
    Replace,
}

pub trait CredentialInput {
    fn prompt(&mut self, mode: InputMode) -> Result<Option<Secret>, CredentialError>;
}

#[cfg(all(windows, feature = "windows-runtime"))]
mod native {
    use super::*;
    use crate::{
        contract::CREDENTIAL_KEY_BYTES,
        credentials::store::{validate_utf16, wipe},
    };
    use std::cell::{Cell, RefCell};
    use windows::{
        Win32::{
            Foundation::{HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
            System::{
                DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
                LibraryLoader::GetModuleHandleW,
                Memory::{GlobalLock, GlobalSize, GlobalUnlock},
                Threading::{GetCurrentProcessId, GetCurrentThreadId},
            },
            UI::{
                Controls::{
                    EM_CANUNDO, EM_EMPTYUNDOBUFFER, EM_GETSEL, EM_REPLACESEL, EM_SETLIMITTEXT,
                    EM_SETPASSWORDCHAR, EM_UNDO,
                },
                Input::KeyboardAndMouse::{
                    GetKeyState, SetFocus, VK_CONTROL, VK_DELETE, VK_INSERT, VK_SHIFT,
                },
                Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
                WindowsAndMessaging::*,
            },
        },
        core::{PCWSTR, w},
    };

    const EDIT_ID: u16 = 100;
    const SUBCLASS_ID: usize = 1;
    const CF_UNICODETEXT: u32 = 13;
    const WIDE_CAPACITY: usize = CREDENTIAL_KEY_BYTES + 1;
    const EMPTY: PCWSTR = w!("");

    /// Modal Win32 input, constructed by the native owner. Call on that owner's UI thread.
    pub struct WindowsNativeInput {
        owner: HWND,
    }

    impl WindowsNativeInput {
        pub fn new(owner: HWND) -> Self {
            Self { owner }
        }
    }

    #[repr(C, align(4))]
    struct DialogTemplate {
        header: DLGTEMPLATE,
        none: [u16; 3], // No menu, predefined dialog class, empty caption.
    }

    struct DialogState {
        mode: InputMode,
        edit: Cell<HWND>,
        hint: Cell<HWND>,
        read_target: Cell<usize>,
        clearing: Cell<bool>,
        closing: Cell<bool>,
        rejected: Cell<bool>,
        result: RefCell<Option<Result<Secret, CredentialError>>>,
    }

    struct WideBuffer(Box<[u16]>);

    impl WideBuffer {
        fn new() -> Self {
            Self(vec![0; WIDE_CAPACITY].into_boxed_slice())
        }
    }

    impl Drop for WideBuffer {
        fn drop(&mut self) {
            wipe(&mut self.0);
        }
    }

    impl CredentialInput for WindowsNativeInput {
        fn prompt(&mut self, mode: InputMode) -> Result<Option<Secret>, CredentialError> {
            let mut owner_pid = 0;
            // SAFETY: no foreign HWND is accepted as the modal owner.
            let owner_thread =
                unsafe { GetWindowThreadProcessId(self.owner, Some(&mut owner_pid)) };
            if owner_thread == 0
                || owner_thread != unsafe { GetCurrentThreadId() }
                || owner_pid != unsafe { GetCurrentProcessId() }
            {
                return Err(CredentialError::InputUnavailable);
            }
            let module =
                unsafe { GetModuleHandleW(None) }.map_err(|_| CredentialError::InputUnavailable)?;
            let template = DialogTemplate {
                header: DLGTEMPLATE {
                    style: WS_POPUP.0
                        | WS_CAPTION.0
                        | WS_SYSMENU.0
                        | DS_MODALFRAME as u32
                        | DS_CENTER as u32,
                    dwExtendedStyle: 0,
                    cdit: 0,
                    x: 0,
                    y: 0,
                    cx: 250,
                    cy: 96,
                },
                none: [0; 3],
            };
            let state = DialogState {
                mode,
                edit: Cell::new(HWND::default()),
                hint: Cell::new(HWND::default()),
                read_target: Cell::new(0),
                clearing: Cell::new(false),
                closing: Cell::new(false),
                rejected: Cell::new(false),
                result: RefCell::new(None),
            };
            // SAFETY: the aligned template and state outlive the entire synchronous modal loop.
            // Dialog and subclass callbacks run on this UI thread and use shared Cell state.
            let result = unsafe {
                DialogBoxIndirectParamW(
                    Some(HINSTANCE(module.0)),
                    &template.header,
                    Some(self.owner),
                    Some(dialog_proc),
                    LPARAM(std::ptr::from_ref(&state) as isize),
                )
            };
            let stored = state.result.into_inner();
            match result {
                1 => stored.ok_or(CredentialError::InputUnavailable)?.map(Some),
                2 => Ok(None),
                _ => Err(CredentialError::InputUnavailable),
            }
        }
    }

    unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
        // SAFETY: the pointer is assigned only from the private synchronous modal entry point,
        // and cleared on destruction. No mutable borrow spans a reentrant Win32 call.
        unsafe {
            if msg == WM_INITDIALOG {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp.0);
            }
            let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const DialogState;
            let Some(state) = pointer.as_ref() else {
                return 0;
            };
            match msg {
                WM_INITDIALOG => {
                    if initialize(hwnd, state).is_err() {
                        close(hwnd, state, 3, None);
                        return 1;
                    }
                    let _ = SetFocus(Some(state.edit.get()));
                    0
                }
                WM_COMMAND if !state.closing.get() => {
                    let id = wp.0 as u16;
                    let event = (wp.0 >> 16) as u16 as u32;
                    if id == IDOK.0 as u16 {
                        if !state.rejected.get() {
                            match collect(state) {
                                Ok(key) => close(hwnd, state, 1, Some(Ok(key))),
                                Err(error) => show_error(state, error),
                            }
                        }
                        return 1;
                    }
                    if id == IDCANCEL.0 as u16 {
                        close(hwnd, state, 2, None);
                        return 1;
                    }
                    if id == EDIT_ID && event == EN_MAXTEXT {
                        show_error(state, CredentialError::TooLong);
                    }
                    0
                }
                WM_CLOSE => {
                    close(hwnd, state, 2, None);
                    1
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    0
                }
                _ => 0,
            }
        }
    }

    fn initialize(hwnd: HWND, state: &DialogState) -> Result<(), CredentialError> {
        let caption = match state.mode {
            InputMode::Setup => w!("设置百炼 API Key"),
            InputMode::Replace => w!("替换百炼 API Key"),
        };
        // SAFETY: hwnd and controls are owned by the current modal dialog on this thread.
        unsafe { SetWindowTextW(hwnd, caption) }.map_err(|_| CredentialError::InputUnavailable)?;
        control(
            hwnd,
            0,
            w!("STATIC"),
            w!("输入百炼 API Key。保存会替换已有值。"),
            WINDOW_STYLE(0),
            [10, 8, 240, 20],
        )?;
        let edit = control(
            hwnd,
            EDIT_ID,
            w!("EDIT"),
            EMPTY,
            WS_BORDER | WS_TABSTOP | WINDOW_STYLE((ES_PASSWORD | ES_AUTOHSCROLL) as u32),
            [10, 30, 240, 46],
        )?;
        state.edit.set(edit);
        let hint = control(
            hwnd,
            0,
            w!("STATIC"),
            EMPTY,
            WINDOW_STYLE(0),
            [10, 50, 240, 65],
        )?;
        state.hint.set(hint);
        control(
            hwnd,
            IDOK.0 as u16,
            w!("BUTTON"),
            w!("保存"),
            WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            [118, 72, 174, 87],
        )?;
        control(
            hwnd,
            IDCANCEL.0 as u16,
            w!("BUTTON"),
            w!("取消"),
            WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            [184, 72, 240, 87],
        )?;
        unsafe {
            SendMessageW(
                edit,
                EM_SETLIMITTEXT,
                Some(WPARAM(CREDENTIAL_KEY_BYTES)),
                None,
            );
            if !SetWindowSubclass(
                edit,
                Some(edit_proc),
                SUBCLASS_ID,
                std::ptr::from_ref(state) as usize,
            )
            .as_bool()
            {
                return Err(CredentialError::InputUnavailable);
            }
        }
        Ok(())
    }

    fn control(
        parent: HWND,
        id: u16,
        class: PCWSTR,
        title: PCWSTR,
        style: WINDOW_STYLE,
        bounds: [i32; 4],
    ) -> Result<HWND, CredentialError> {
        let [left, top, right, bottom] = bounds;
        let mut rect = RECT {
            left,
            top,
            right,
            bottom,
        };
        // SAFETY: class/title are static strings. The HMENU value supplies the child control ID.
        unsafe {
            MapDialogRect(parent, &mut rect).map_err(|_| CredentialError::InputUnavailable)?;
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                title,
                WS_CHILD | WS_VISIBLE | style,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                Some(parent),
                Some(HMENU(id as usize as *mut _)),
                None,
                None,
            )
        }
        .map_err(|_| CredentialError::InputUnavailable)
    }

    fn show_error(state: &DialogState, error: CredentialError) {
        state.rejected.set(true);
        let message = match error {
            CredentialError::TooLong => w!("输入过长，请修改后再保存。"),
            CredentialError::InvalidInput => w!("请输入有效的 API Key，不含控制字符。"),
            _ => w!("无法完成凭据输入，请取消后重试。"),
        };
        let _ = unsafe { SetWindowTextW(state.hint.get(), message) };
    }

    fn clear_error(state: &DialogState) {
        if state.rejected.replace(false) {
            let _ = unsafe { SetWindowTextW(state.hint.get(), EMPTY) };
        }
    }

    fn close(
        hwnd: HWND,
        state: &DialogState,
        result: isize,
        outcome: Option<Result<Secret, CredentialError>>,
    ) {
        if state.closing.replace(true) {
            return;
        }
        let edit = state.edit.get();
        let cleared = if edit == HWND::default() {
            true
        } else {
            state.clearing.set(true);
            let reset = unsafe {
                SendMessageW(edit, WM_SETTEXT, None, Some(LPARAM(EMPTY.0 as isize))).0 != 0
            };
            state.clearing.set(false);
            unsafe {
                SendMessageW(edit, EM_EMPTYUNDOBUFFER, None, None);
                reset && GetWindowTextLengthW(edit) == 0
            }
        };
        let (result, outcome) = if cleared {
            (result, outcome)
        } else {
            (3, None)
        };
        state.result.replace(outcome);
        if unsafe { EndDialog(hwnd, result) }.is_err() {
            state.result.replace(None);
            show_error(state, CredentialError::InputUnavailable);
            state.closing.set(false);
        }
    }

    fn current_text(state: &DialogState) -> Result<(WideBuffer, usize), CredentialError> {
        let edit = state.edit.get();
        let length = unsafe { GetWindowTextLengthW(edit) } as usize;
        if length > CREDENTIAL_KEY_BYTES {
            return Err(CredentialError::TooLong);
        }
        let mut buffer = WideBuffer::new();
        let dest = buffer.0.as_mut_ptr() as usize;
        state.read_target.set(dest);
        // SAFETY: the fixed buffer is live for the synchronous call. Subclass permits only
        // this specific pointer and count during extraction.
        let copied = unsafe {
            SendMessageW(
                edit,
                WM_GETTEXT,
                Some(WPARAM(WIDE_CAPACITY)),
                Some(LPARAM(dest as isize)),
            )
            .0
        };
        state.read_target.set(0);
        if copied != length as isize {
            return Err(CredentialError::InputUnavailable);
        }
        Ok((buffer, length))
    }

    fn collect(state: &DialogState) -> Result<Secret, CredentialError> {
        let (buffer, length) = current_text(state)?;
        Secret::from_utf16(&buffer.0[..length])
    }

    unsafe extern "system" fn edit_proc(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
        id: usize,
        pointer: usize,
    ) -> LRESULT {
        // SAFETY: the dialog owns this state until the modal loop ends, and this
        // subclass lives only on its child control. Calls are synchronous on its UI thread.
        unsafe {
            let state = &*(pointer as *const DialogState);
            match msg {
                WM_NCDESTROY => {
                    let _ = RemoveWindowSubclass(hwnd, Some(edit_proc), id);
                    return DefSubclassProc(hwnd, msg, wp, lp);
                }
                WM_COPY | WM_CUT | WM_UNDO | EM_UNDO | EM_CANUNDO | WM_CONTEXTMENU
                | EM_REPLACESEL | EM_SETLIMITTEXT | EM_SETPASSWORDCHAR => return LRESULT(0),
                WM_GETTEXT
                    if state.read_target.get() == 0
                        || state.read_target.get() != lp.0 as usize
                        || wp.0 != WIDE_CAPACITY =>
                {
                    return LRESULT(0);
                }
                WM_SETTEXT if !state.clearing.get() || lp.0 as usize != EMPTY.0 as usize => {
                    return LRESULT(0);
                }
                WM_PASTE => {
                    match paste(hwnd, state) {
                        Ok(()) => clear_error(state),
                        Err(error) => show_error(state, error),
                    }
                    return LRESULT(0);
                }
                WM_CHAR if wp.0 == 0x16 => {
                    SendMessageW(hwnd, WM_PASTE, None, None);
                    return LRESULT(0);
                }
                WM_CHAR if matches!(wp.0, 0x03 | 0x18 | 0x19 | 0x1a) => return LRESULT(0),
                WM_CHAR if wp.0 >= 0x20 || wp.0 == 0x08 => clear_error(state),
                WM_IME_COMPOSITION | WM_IME_CHAR | WM_CLEAR => clear_error(state),
                WM_SYSKEYDOWN if wp.0 == 0x08 => return LRESULT(0), // Legacy Alt+Backspace undo.
                WM_KEYDOWN => {
                    let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
                    let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                    if shift && wp.0 == VK_INSERT.0 as usize {
                        SendMessageW(hwnd, WM_PASTE, None, None);
                        return LRESULT(0);
                    }
                    if (shift && wp.0 == VK_DELETE.0 as usize)
                        || (ctrl && matches!(wp.0, 0x43 | 0x56 | 0x58 | 0x59 | 0x5a))
                        || (ctrl && wp.0 == VK_INSERT.0 as usize)
                    {
                        return LRESULT(0);
                    }
                    if wp.0 == VK_DELETE.0 as usize {
                        clear_error(state);
                    }
                }
                _ => {}
            }
            let result = DefSubclassProc(hwnd, msg, wp, lp);
            if matches!(
                msg,
                WM_CHAR | WM_KEYDOWN | WM_IME_COMPOSITION | WM_IME_CHAR | WM_CLEAR | WM_SETTEXT
            ) {
                DefSubclassProc(hwnd, EM_EMPTYUNDOBUFFER, WPARAM(0), LPARAM(0));
            }
            result
        }
    }

    struct Clipboard;
    impl Drop for Clipboard {
        fn drop(&mut self) {
            let _ = unsafe { CloseClipboard() };
        }
    }

    struct ClipboardLock(HGLOBAL);
    impl Drop for ClipboardLock {
        fn drop(&mut self) {
            let _ = unsafe { GlobalUnlock(self.0) };
        }
    }

    fn paste(hwnd: HWND, state: &DialogState) -> Result<(), CredentialError> {
        let (current, length) = current_text(state)?;
        let mut start = 0u32;
        let mut end = 0u32;
        // SAFETY: OpenClipboard and GlobalLock are paired by the guards. The bounded
        // clipboard view is read-only and is dropped before unlocking the caller's clipboard.
        unsafe {
            SendMessageW(
                hwnd,
                EM_GETSEL,
                Some(WPARAM(std::ptr::from_mut(&mut start) as usize)),
                Some(LPARAM(std::ptr::from_mut(&mut end) as isize)),
            );
            let (start, end) = (start as usize, end as usize);
            if start > end || end > length {
                return Err(CredentialError::InputUnavailable);
            }
            OpenClipboard(Some(hwnd)).map_err(|_| CredentialError::InputUnavailable)?;
            let _clipboard = Clipboard;
            let global = HGLOBAL(
                GetClipboardData(CF_UNICODETEXT)
                    .map_err(|_| CredentialError::InvalidInput)?
                    .0,
            );
            let raw = GlobalLock(global).cast::<u16>();
            if raw.is_null() {
                return Err(CredentialError::InputUnavailable);
            }
            let _lock = ClipboardLock(global);
            let size = GlobalSize(global) / size_of::<u16>();
            if size == 0 {
                return Err(CredentialError::InvalidInput);
            }
            let view = std::slice::from_raw_parts(raw, size.min(WIDE_CAPACITY));
            let count =
                view.iter()
                    .position(|&unit| unit == 0)
                    .ok_or(if size >= WIDE_CAPACITY {
                        CredentialError::TooLong
                    } else {
                        CredentialError::InvalidInput
                    })?;
            // CF_UNICODETEXT terminates at the first NUL. Text following that terminator
            // in allocation padding does not belong to the clipboard string.
            validate_utf16(&view[..count])?;
            let combined = length - (end - start) + count;
            if combined > CREDENTIAL_KEY_BYTES {
                return Err(CredentialError::TooLong);
            }
            let mut candidate = WideBuffer::new();
            candidate.0[..start].copy_from_slice(&current.0[..start]);
            candidate.0[start..start + count].copy_from_slice(&view[..count]);
            candidate.0[start + count..combined].copy_from_slice(&current.0[end..length]);
            validate_utf16(&candidate.0[..combined])?;
            // Replace exactly the selection, with fCanUndo=false. Calling the next
            // subclass directly keeps external WM/EM replacement blocked.
            DefSubclassProc(hwnd, EM_REPLACESEL, WPARAM(0), LPARAM(raw as isize));
            DefSubclassProc(hwnd, EM_EMPTYUNDOBUFFER, WPARAM(0), LPARAM(0));
            if GetWindowTextLengthW(hwnd) != combined as i32 {
                return Err(CredentialError::InputUnavailable);
            }
        }
        Ok(())
    }
}

#[cfg(all(windows, feature = "windows-runtime"))]
pub use native::WindowsNativeInput;

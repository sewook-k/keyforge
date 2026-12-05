use directories::ProjectDirs;
use keyforge_config::{
    ActionResult, ActionStatus, ConnectedKeyboardActivation, Profile, Recovery, RecoveryAction,
    RepositoryError, Settings, SettingsRepository, validate,
};
use keyforge_engine::{CompileError, CompiledRules};
use keyforge_platform_windows::{
    DeviceInventoryError, HookService, LaunchAtLoginError, LaunchAtLoginRegistration,
    list_connected_keyboards, refresh_launch_at_login_command, restore_launch_at_login,
    set_launch_at_login, snapshot_launch_at_login,
};
pub use keyforge_platform_windows::{
    KeyCaptureDrain, KeyCaptureSession, KeyboardDeviceInfo, record_window_system_key,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use thiserror::Error;

const MAX_ACTIVITY: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeState {
    pub engine_state: EngineState,
    pub active_profile_count: usize,
    pub hook_installed: bool,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EngineState {
    Running,
    Paused,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub settings: Settings,
    pub runtime: RuntimeState,
    pub activity: Vec<ActionResult>,
    pub settings_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveResponse {
    pub settings: Settings,
    pub result: ActionResult,
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    Repository(#[from] RepositoryError),
    #[error("Windows startup registration could not be updated: {0}")]
    Startup(#[from] LaunchAtLoginError),
    #[error(
        "settings were not saved and the previous Windows startup registration could not be restored: {original}; rollback: {rollback}"
    )]
    StartupRollback {
        original: RepositoryError,
        rollback: LaunchAtLoginError,
    },
}

trait LaunchAtLoginRegistrar: Send + Sync {
    fn snapshot(&self) -> Result<LaunchAtLoginRegistration, LaunchAtLoginError>;
    fn set_enabled(&self, enabled: bool) -> Result<(), LaunchAtLoginError>;
    fn restore(&self, registration: &LaunchAtLoginRegistration) -> Result<(), LaunchAtLoginError>;
    fn refresh_command(&self) -> Result<bool, LaunchAtLoginError>;
}

struct WindowsLaunchAtLoginRegistrar;

impl LaunchAtLoginRegistrar for WindowsLaunchAtLoginRegistrar {
    fn snapshot(&self) -> Result<LaunchAtLoginRegistration, LaunchAtLoginError> {
        snapshot_launch_at_login()
    }

    fn set_enabled(&self, enabled: bool) -> Result<(), LaunchAtLoginError> {
        set_launch_at_login(enabled)
    }

    fn restore(&self, registration: &LaunchAtLoginRegistration) -> Result<(), LaunchAtLoginError> {
        restore_launch_at_login(registration)
    }

    fn refresh_command(&self) -> Result<bool, LaunchAtLoginError> {
        refresh_launch_at_login_command()
    }
}

pub struct AppService {
    repository: Arc<SettingsRepository>,
    settings: RwLock<Settings>,
    hook: Mutex<Option<HookService>>,
    hook_error: RwLock<Option<String>>,
    activity: Mutex<VecDeque<ActionResult>>,
    active_profile_count: AtomicUsize,
    operation: Mutex<()>,
    launch_at_login: Arc<dyn LaunchAtLoginRegistrar>,
}

impl AppService {
    pub fn new_default() -> anyhow::Result<Self> {
        let project = ProjectDirs::from("com", "KeyForge", "KeyForge")
            .ok_or_else(|| anyhow::anyhow!("unable to resolve LOCALAPPDATA"))?;
        let path = project.data_local_dir().join("settings.json");
        Self::new(path, true)
    }

    pub fn new(path: PathBuf, enable_hooks: bool) -> anyhow::Result<Self> {
        Self::new_with_launch_at_login_registrar(
            path,
            enable_hooks,
            Arc::new(WindowsLaunchAtLoginRegistrar),
        )
    }

    fn new_with_launch_at_login_registrar(
        path: PathBuf,
        enable_hooks: bool,
        launch_at_login: Arc<dyn LaunchAtLoginRegistrar>,
    ) -> anyhow::Result<Self> {
        let repository = Arc::new(SettingsRepository::new(path));
        let mut settings = repository.load_or_default()?;
        if !repository.path().exists() {
            settings = repository.save(settings, 0)?;
        }
        let (compiled, active_profile_count) = compile_for_connected_keyboards(
            &settings,
            &list_connected_keyboards().unwrap_or_default(),
        );
        let (hook, hook_error) = if enable_hooks {
            match compiled {
                Ok(compiled) => match HookService::start(compiled) {
                    Ok(hook) => (Some(hook), None),
                    Err(error) => (None, Some(error.to_string())),
                },
                Err(error) => (None, Some(format!("input rules are unavailable: {error}"))),
            }
        } else {
            (None, Some("input hooks disabled for this service".into()))
        };
        let service = Self {
            repository,
            settings: RwLock::new(settings),
            hook: Mutex::new(hook),
            hook_error: RwLock::new(hook_error),
            activity: Mutex::new(VecDeque::new()),
            active_profile_count: AtomicUsize::new(active_profile_count),
            operation: Mutex::new(()),
            launch_at_login,
        };
        if service.launch_at_login_enabled() {
            service.refresh_launch_at_login();
        }
        Ok(service)
    }

    /// Fail-open: a stale or unwritable registration must not stop startup.
    fn refresh_launch_at_login(&self) {
        let result = match self.launch_at_login.refresh_command() {
            Ok(false) => return,
            Ok(true) => ActionResult::success(
                "refresh_launch_at_login",
                "Windows 시작 프로그램 경로를 현재 KeyForge 실행 파일로 갱신했습니다",
                None,
            ),
            Err(error) => ActionResult {
                action_id: uuid::Uuid::new_v4(),
                action_type: "refresh_launch_at_login".into(),
                status: ActionStatus::Warning,
                message: "Windows 시작 프로그램 경로를 갱신하지 못했습니다".into(),
                revision: None,
                timestamp: chrono::Utc::now(),
                recovery: Some(Recovery {
                    attempted: true,
                    succeeded: Some(false),
                    message: Some(error.to_string()),
                    actions: vec![RecoveryAction::Retry],
                }),
                details: None,
            },
        };
        self.push_activity(result);
    }

    pub fn bootstrap(&self) -> Bootstrap {
        Bootstrap {
            settings: self.settings.read().clone(),
            runtime: self.runtime_state(),
            activity: self.activity.lock().iter().cloned().collect(),
            settings_path: self.repository.path().display().to_string(),
        }
    }

    pub fn runtime_state(&self) -> RuntimeState {
        let hook = self.hook.lock();
        let installed = hook.as_ref().is_some_and(HookService::is_installed);
        let paused = hook.as_ref().is_some_and(HookService::is_paused);
        RuntimeState {
            engine_state: if !installed {
                EngineState::Error
            } else if paused {
                EngineState::Paused
            } else {
                EngineState::Running
            },
            active_profile_count: self.active_profile_count.load(Ordering::Acquire),
            hook_installed: installed,
            capabilities: vec![
                "keyboard_remap".into(),
                "mouse_remap".into(),
                "atomic_settings".into(),
                "backup_restore".into(),
                "activity_feed".into(),
                "device_inventory".into(),
            ],
        }
    }

    pub fn connected_keyboards(&self) -> Result<Vec<KeyboardDeviceInfo>, DeviceInventoryError> {
        let keyboards = list_connected_keyboards()?;
        self.refresh_keyboard_activated_profiles(&keyboards);
        Ok(keyboards)
    }

    fn refresh_keyboard_activated_profiles(&self, keyboards: &[KeyboardDeviceInfo]) {
        let settings = self.settings.read().clone();
        let (compiled, active_profile_count) =
            compile_for_connected_keyboards(&settings, keyboards);
        let Ok(compiled) = compiled else {
            return;
        };
        if let Some(hook) = self.hook.lock().as_ref().filter(|hook| hook.is_installed()) {
            hook.update_rules(compiled);
        }
        self.active_profile_count
            .store(active_profile_count, Ordering::Release);
    }

    pub fn set_key_capture_window(&self, hwnd: isize) {
        if let Some(hook) = self.hook.lock().as_ref() {
            hook.set_key_capture_window(hwnd);
        }
    }

    pub fn begin_key_capture(&self) -> Result<KeyCaptureSession, String> {
        if let Some(hook) = self.hook.lock().as_ref().filter(|hook| hook.is_installed()) {
            return hook.begin_key_capture().map_err(|error| error.to_string());
        }
        Err(self
            .hook_error
            .read()
            .clone()
            .unwrap_or_else(|| "Windows input hook is unavailable".into()))
    }

    pub fn end_key_capture(&self, session_id: u64) -> bool {
        self.hook
            .lock()
            .as_ref()
            .is_some_and(|hook| hook.end_key_capture(session_id))
    }

    pub fn force_end_key_capture(&self) {
        if let Some(hook) = self.hook.lock().as_ref() {
            hook.force_end_key_capture();
        }
    }

    pub fn drain_key_capture_events(&self, session_id: u64) -> KeyCaptureDrain {
        self.hook
            .lock()
            .as_ref()
            .map(|hook| hook.drain_key_capture_events(session_id))
            .unwrap_or(KeyCaptureDrain {
                session_id,
                active: false,
                overflowed: false,
                events: Vec::new(),
            })
    }

    pub fn close_to_tray(&self) -> bool {
        self.settings.read().preferences.close_to_tray
    }

    pub fn start_minimized(&self) -> bool {
        self.settings.read().preferences.start_minimized
    }

    pub fn launch_at_login_enabled(&self) -> bool {
        self.settings.read().preferences.launch_at_login
    }

    pub fn shutdown(&self) {
        if let Some(mut hook) = self.hook.lock().take() {
            hook.stop();
        }
    }

    pub fn save_and_apply(
        &self,
        draft: Settings,
        expected_revision: u64,
    ) -> Result<SaveResponse, ServiceError> {
        let _operation = self.operation.lock();
        validate(&draft).map_err(RepositoryError::from)?;

        let current = self.settings.read().clone();
        if current.revision != expected_revision {
            return Err(RepositoryError::StaleRevision {
                expected: expected_revision,
                current: current.revision,
            }
            .into());
        }

        let startup_changed =
            draft.preferences.launch_at_login != current.preferences.launch_at_login;
        let startup_snapshot = if startup_changed {
            Some(self.launch_at_login.snapshot()?)
        } else {
            None
        };
        if startup_changed {
            self.launch_at_login
                .set_enabled(draft.preferences.launch_at_login)?;
        }

        let mut response = match self.save_and_apply_locked(draft, expected_revision) {
            Ok(response) => response,
            Err(original) => {
                if let Some(snapshot) = startup_snapshot
                    && let Err(rollback) = self.launch_at_login.restore(&snapshot)
                {
                    return Err(ServiceError::StartupRollback { original, rollback });
                }
                return Err(original.into());
            }
        };

        if startup_changed {
            response.result.action_type = "set_launch_at_login".into();
            response.result.message = if response.settings.preferences.launch_at_login {
                "Windows 시작 프로그램에 KeyForge를 등록하고 설정을 적용했습니다."
            } else {
                "Windows 시작 프로그램에서 KeyForge 등록을 해제하고 설정을 적용했습니다."
            }
            .into();
            response.result.details = Some(json!({
                "stage": "verified",
                "settingsPath": self.repository.path(),
                "launchAtLogin": response.settings.preferences.launch_at_login,
                "startupRegistrationChanged": true,
            }));
            self.replace_activity(response.result.clone());
        }

        Ok(response)
    }

    fn save_and_apply_locked(
        &self,
        draft: Settings,
        expected_revision: u64,
    ) -> Result<SaveResponse, RepositoryError> {
        let (compiled, active_profile_count) = compile_for_connected_keyboards(
            &draft,
            &list_connected_keyboards().unwrap_or_default(),
        );
        let compiled = compiled.map_err(|error| {
            RepositoryError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                error.to_string(),
            ))
        })?;
        let saved = self.repository.save(draft, expected_revision)?;
        let mut compiled = compiled;
        if compiled.revision() != saved.revision {
            compiled = compile_for_connected_keyboards(
                &saved,
                &list_connected_keyboards().unwrap_or_default(),
            )
            .0
            .map_err(|error| {
                RepositoryError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    error.to_string(),
                ))
            })?;
        }

        let mut result =
            if let Some(hook) = self.hook.lock().as_ref().filter(|hook| hook.is_installed()) {
                hook.update_rules(compiled);
                ActionResult::success(
                    "save_settings",
                    "프로필을 저장하고 적용했습니다",
                    Some(saved.revision),
                )
            } else {
                ActionResult {
                    action_id: uuid::Uuid::new_v4(),
                    action_type: "save_settings".into(),
                    status: ActionStatus::Warning,
                    message: "설정은 저장했지만 입력 엔진에 적용하지 못했습니다".into(),
                    revision: Some(saved.revision),
                    timestamp: chrono::Utc::now(),
                    recovery: Some(Recovery {
                        attempted: false,
                        succeeded: None,
                        message: self.hook_error.read().clone(),
                        actions: vec![RecoveryAction::Retry, RecoveryAction::OpenLogs],
                    }),
                    details: None,
                }
            };
        result.details = Some(json!({"stage": "verified", "settingsPath": self.repository.path()}));
        *self.settings.write() = saved.clone();
        self.active_profile_count
            .store(active_profile_count, Ordering::Release);
        self.push_activity(result.clone());
        Ok(SaveResponse {
            settings: saved,
            result,
        })
    }

    pub fn set_engine_paused(&self, paused: bool) -> ActionResult {
        let result = if let Some(hook) = self.hook.lock().as_ref() {
            hook.set_paused(paused);
            ActionResult::success(
                if paused {
                    "pause_engine"
                } else {
                    "resume_engine"
                },
                if paused {
                    "모든 입력 규칙을 일시정지했습니다"
                } else {
                    "입력 엔진을 다시 시작했습니다"
                },
                Some(self.settings.read().revision),
            )
        } else {
            ActionResult::error(
                "pause_engine",
                "입력 엔진을 사용할 수 없습니다",
                Recovery {
                    attempted: false,
                    succeeded: None,
                    message: self.hook_error.read().clone(),
                    actions: vec![RecoveryAction::OpenLogs],
                },
            )
        };
        self.push_activity(result.clone());
        result
    }

    pub fn create_backup(&self) -> ActionResult {
        let _operation = self.operation.lock();
        let result = match self.repository.create_backup() {
            Ok(path) => {
                let mut result = ActionResult::success(
                    "create_backup",
                    "설정 백업을 만들었습니다",
                    Some(self.settings.read().revision),
                );
                result.details = Some(json!({"path": path}));
                result
            }
            Err(error) => ActionResult::error(
                "create_backup",
                "설정 백업을 만들지 못했습니다",
                Recovery {
                    attempted: false,
                    succeeded: None,
                    message: Some(error.to_string()),
                    actions: vec![RecoveryAction::Retry, RecoveryAction::OpenLogs],
                },
            ),
        };
        self.push_activity(result.clone());
        result
    }

    pub fn restore_backup(&self, expected_revision: u64) -> Result<SaveResponse, ServiceError> {
        let previous_launch_at_login = self.launch_at_login_enabled();
        let mut backup = self.repository.load_backup()?;
        backup.revision = expected_revision;
        let mut response = self.save_and_apply(backup, expected_revision)?;
        let startup_changed =
            previous_launch_at_login != response.settings.preferences.launch_at_login;
        response.result.action_type = "restore_backup".into();
        response.result.message = if startup_changed {
            "백업을 복원하고 Windows 시작 프로그램 설정을 적용했습니다."
        } else {
            "백업을 복원하고 적용했습니다."
        }
        .into();
        response.result.details = Some(json!({
            "stage": "verified",
            "settingsPath": self.repository.path(),
            "launchAtLogin": response.settings.preferences.launch_at_login,
            "startupRegistrationChanged": startup_changed,
        }));
        self.replace_activity(response.result.clone());
        Ok(response)
    }

    pub fn activity(&self) -> Vec<ActionResult> {
        self.activity.lock().iter().cloned().collect()
    }

    pub fn record_result(&self, result: ActionResult) {
        self.push_activity(result);
    }

    fn push_activity(&self, result: ActionResult) {
        let mut activity = self.activity.lock();
        activity.push_front(result);
        activity.truncate(MAX_ACTIVITY);
    }

    fn replace_activity(&self, result: ActionResult) {
        let mut activity = self.activity.lock();
        if let Some(existing) = activity
            .iter_mut()
            .find(|item| item.action_id == result.action_id)
        {
            *existing = result;
        } else {
            activity.push_front(result);
            activity.truncate(MAX_ACTIVITY);
        }
    }
}

/// Builds the hook snapshot for profiles that are currently eligible to run.
/// A low-level Windows keyboard hook does not contain a Raw Input device handle,
/// so activation intentionally means "selected keyboard is connected", not
/// "only events originating from that physical keyboard".
fn compile_for_connected_keyboards(
    settings: &Settings,
    keyboards: &[KeyboardDeviceInfo],
) -> (Result<CompiledRules, CompileError>, usize) {
    let mut active_settings = settings.clone();
    active_settings
        .profiles
        .retain(|profile| profile_is_active(profile, keyboards));
    let active_profile_count = active_settings
        .profiles
        .iter()
        .filter(|profile| profile.enabled && !profile.archived)
        .count();
    (
        CompiledRules::compile(&active_settings),
        active_profile_count,
    )
}

fn profile_is_active(profile: &Profile, keyboards: &[KeyboardDeviceInfo]) -> bool {
    profile.activation.connected_keyboards.is_empty()
        || profile
            .activation
            .connected_keyboards
            .iter()
            .any(|activation| {
                keyboards
                    .iter()
                    .any(|keyboard| keyboard_matches_activation(keyboard, activation))
            })
}

fn keyboard_matches_activation(
    keyboard: &KeyboardDeviceInfo,
    activation: &ConnectedKeyboardActivation,
) -> bool {
    let has_hardware_identity = activation
        .vendor_id
        .as_deref()
        .is_some_and(|value| !value.is_empty())
        || activation
            .product_id
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        || activation
            .interface_id
            .as_deref()
            .is_some_and(|value| !value.is_empty());
    keyboard.is_virtual == activation.is_virtual
        && optional_equals(
            activation.vendor_id.as_deref(),
            keyboard.vendor_id.as_deref(),
        )
        && optional_equals(
            activation.product_id.as_deref(),
            keyboard.product_id.as_deref(),
        )
        && optional_equals(
            activation.interface_id.as_deref(),
            keyboard.interface_id.as_deref(),
        )
        && (has_hardware_identity
            || (optional_contains(
                activation.manufacturer_contains.as_deref(),
                keyboard.manufacturer.as_deref(),
            ) && optional_contains(activation.name_contains.as_deref(), Some(&keyboard.name))))
}

fn optional_equals(expected: Option<&str>, actual: Option<&str>) -> bool {
    match expected.filter(|value| !value.is_empty()) {
        Some(expected) => actual.is_some_and(|actual| actual.eq_ignore_ascii_case(expected)),
        None => true,
    }
}

fn optional_contains(expected: Option<&str>, actual: Option<&str>) -> bool {
    match expected.filter(|value| !value.is_empty()) {
        Some(expected) => {
            actual.is_some_and(|actual| actual.to_lowercase().contains(&expected.to_lowercase()))
        }
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keyforge_config::{
        Action, ConditionGroup, ConditionOperator, MatchCondition, Profile, ProfileScope, Rule,
        Settings, TextOperator,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use tempfile::tempdir;

    struct FakeLaunchAtLoginRegistrar {
        registration: Mutex<LaunchAtLoginRegistration>,
        fail_set: AtomicBool,
        set_calls: AtomicUsize,
        refresh_calls: AtomicUsize,
    }

    impl FakeLaunchAtLoginRegistrar {
        fn new(command: Option<&str>) -> Self {
            Self {
                registration: Mutex::new(LaunchAtLoginRegistration {
                    command: command.map(str::to_owned),
                    startup_approved: None,
                }),
                fail_set: AtomicBool::new(false),
                set_calls: AtomicUsize::new(0),
                refresh_calls: AtomicUsize::new(0),
            }
        }

        fn registration(&self) -> LaunchAtLoginRegistration {
            self.registration.lock().clone()
        }
    }

    impl LaunchAtLoginRegistrar for FakeLaunchAtLoginRegistrar {
        fn snapshot(&self) -> Result<LaunchAtLoginRegistration, LaunchAtLoginError> {
            Ok(self.registration())
        }

        fn set_enabled(&self, enabled: bool) -> Result<(), LaunchAtLoginError> {
            if self.fail_set.load(Ordering::SeqCst) {
                return Err(LaunchAtLoginError::Registry(
                    "injected registry failure".into(),
                ));
            }
            self.set_calls.fetch_add(1, Ordering::SeqCst);
            self.registration.lock().command = enabled.then(|| "\"fake-keyforge.exe\"".into());
            Ok(())
        }

        fn restore(
            &self,
            registration: &LaunchAtLoginRegistration,
        ) -> Result<(), LaunchAtLoginError> {
            *self.registration.lock() = registration.clone();
            Ok(())
        }

        fn refresh_command(&self) -> Result<bool, LaunchAtLoginError> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            let mut registration = self.registration.lock();
            let current = Some("\"fake-keyforge.exe\"".to_owned());
            if registration.command == current {
                return Ok(false);
            }
            registration.command = current;
            Ok(true)
        }
    }

    fn service_with_registrar(
        path: PathBuf,
        registrar: Arc<FakeLaunchAtLoginRegistrar>,
    ) -> AppService {
        AppService::new_with_launch_at_login_registrar(path, false, registrar).unwrap()
    }

    fn keyboard(vendor_id: &str, product_id: &str, name: &str) -> KeyboardDeviceInfo {
        KeyboardDeviceInfo {
            id: format!("rawkbd-{vendor_id}-{product_id}"),
            name: name.into(),
            device_path: format!(r"\\?\HID#VID_{vendor_id}&PID_{product_id}"),
            manufacturer: Some("KeyForge Test Labs".into()),
            instance_id: None,
            container_id: None,
            hardware_ids: Vec::new(),
            location_paths: Vec::new(),
            vendor_id: Some(vendor_id.into()),
            product_id: Some(product_id.into()),
            interface_id: Some("00".into()),
            keyboard_type: 4,
            keyboard_sub_type: 0,
            keyboard_mode: 1,
            function_key_count: 12,
            indicator_count: 3,
            total_key_count: 104,
            is_virtual: false,
            source: "raw_input".into(),
        }
    }

    #[test]
    fn keyboard_activation_only_compiles_profiles_for_connected_keyboards() {
        let mut settings = Settings::default();
        let mut selected = Profile::new("Keychron profile");
        selected.rules.push(Rule::key_remap("CapsLock", "Escape"));
        selected
            .activation
            .connected_keyboards
            .push(ConnectedKeyboardActivation {
                vendor_id: Some("3434".into()),
                product_id: Some("01A0".into()),
                interface_id: Some("00".into()),
                manufacturer_contains: Some("keyforge test".into()),
                name_contains: Some("Keychron".into()),
                is_virtual: false,
            });
        settings.profiles = vec![selected];

        let (compiled, active_profiles) = compile_for_connected_keyboards(
            &settings,
            &[keyboard(
                "3434",
                "01A0",
                "Keychron K8 Pro (Windows display name)",
            )],
        );
        assert_eq!(active_profiles, 1);
        assert_eq!(compiled.unwrap().len(), 1);

        let (compiled, active_profiles) = compile_for_connected_keyboards(
            &settings,
            &[keyboard("046D", "C31C", "Logitech MX Keys")],
        );
        assert_eq!(active_profiles, 0);
        assert!(compiled.unwrap().is_empty());
    }

    #[test]
    fn launch_at_login_commits_settings_and_registry_as_one_operation() {
        let dir = tempdir().unwrap();
        let registrar = Arc::new(FakeLaunchAtLoginRegistrar::new(None));
        let service = service_with_registrar(dir.path().join("settings.json"), registrar.clone());
        let initial = service.bootstrap();
        let mut draft = initial.settings.clone();
        draft.preferences.launch_at_login = true;

        let response = service
            .save_and_apply(draft, initial.settings.revision)
            .unwrap();

        assert!(response.settings.preferences.launch_at_login);
        assert_eq!(response.result.action_type, "set_launch_at_login");
        assert_eq!(
            registrar.registration().command.as_deref(),
            Some("\"fake-keyforge.exe\"")
        );
        assert_eq!(registrar.set_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn startup_repoints_an_enabled_registration_at_the_running_executable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let first = service_with_registrar(
            path.clone(),
            Arc::new(FakeLaunchAtLoginRegistrar::new(None)),
        );
        let initial = first.bootstrap();
        let mut draft = initial.settings.clone();
        draft.preferences.launch_at_login = true;
        first
            .save_and_apply(draft, initial.settings.revision)
            .unwrap();
        drop(first);

        // The EXE was moved or replaced by a newer, differently named portable build.
        let registrar = Arc::new(FakeLaunchAtLoginRegistrar::new(Some(
            "\"C:\\Downloads\\KeyForge_0.1.18_portable.exe\"",
        )));
        let service = service_with_registrar(path, registrar.clone());

        assert_eq!(
            registrar.registration().command.as_deref(),
            Some("\"fake-keyforge.exe\"")
        );
        assert_eq!(
            service.bootstrap().activity[0].action_type,
            "refresh_launch_at_login"
        );
    }

    #[test]
    fn startup_leaves_registration_alone_when_launch_at_login_is_off() {
        let dir = tempdir().unwrap();
        let registrar = Arc::new(FakeLaunchAtLoginRegistrar::new(Some("\"other.exe\"")));
        service_with_registrar(dir.path().join("settings.json"), registrar.clone());

        assert_eq!(registrar.refresh_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            registrar.registration().command.as_deref(),
            Some("\"other.exe\"")
        );
    }

    #[test]
    fn launch_at_login_registry_failure_leaves_settings_unchanged() {
        let dir = tempdir().unwrap();
        let registrar = Arc::new(FakeLaunchAtLoginRegistrar::new(None));
        registrar.fail_set.store(true, Ordering::SeqCst);
        let service = service_with_registrar(dir.path().join("settings.json"), registrar.clone());
        let initial = service.bootstrap();
        let mut draft = initial.settings.clone();
        draft.preferences.launch_at_login = true;

        let error = service
            .save_and_apply(draft, initial.settings.revision)
            .unwrap_err();

        assert!(matches!(
            error,
            ServiceError::Startup(LaunchAtLoginError::Registry(_))
        ));
        assert_eq!(service.bootstrap().settings, initial.settings);
        assert_eq!(registrar.registration().command, None);
        assert_eq!(registrar.set_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stale_settings_save_restores_the_previous_startup_registration() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let registrar = Arc::new(FakeLaunchAtLoginRegistrar::new(Some("\"before.exe\"")));
        let service = service_with_registrar(path.clone(), registrar.clone());
        let initial = service.bootstrap();

        let competing_repository = SettingsRepository::new(&path);
        let mut competing_draft = initial.settings.clone();
        competing_draft.profiles[0].name = "External update".into();
        competing_repository
            .save(competing_draft, initial.settings.revision)
            .unwrap();

        let mut draft = initial.settings.clone();
        draft.preferences.launch_at_login = true;
        let error = service
            .save_and_apply(draft, initial.settings.revision)
            .unwrap_err();

        assert!(matches!(
            error,
            ServiceError::Repository(RepositoryError::StaleRevision { .. })
        ));
        assert_eq!(
            registrar.registration().command.as_deref(),
            Some("\"before.exe\"")
        );
    }

    #[test]
    fn backup_restore_applies_the_backed_up_startup_setting() {
        let dir = tempdir().unwrap();
        let registrar = Arc::new(FakeLaunchAtLoginRegistrar::new(None));
        let service = service_with_registrar(dir.path().join("settings.json"), registrar.clone());
        let initial = service.bootstrap();
        assert_eq!(service.create_backup().status, ActionStatus::Success);

        let mut enabled = initial.settings.clone();
        enabled.preferences.launch_at_login = true;
        let enabled = service
            .save_and_apply(enabled, initial.settings.revision)
            .unwrap();
        assert!(service.launch_at_login_enabled());

        let restored = service.restore_backup(enabled.settings.revision).unwrap();
        assert!(!restored.settings.preferences.launch_at_login);
        assert_eq!(restored.result.action_type, "restore_backup");
        assert_eq!(registrar.registration().command, None);
    }

    #[test]
    fn save_without_hook_is_warning_but_verified_and_revisioned() {
        let dir = tempdir().unwrap();
        let service = AppService::new(dir.path().join("settings.json"), false).unwrap();
        let initial = service.bootstrap();
        let mut draft = initial.settings.clone();
        draft.profiles.push(Profile::new("Global"));
        let response = service
            .save_and_apply(draft, initial.settings.revision)
            .unwrap();
        assert_eq!(response.settings.revision, initial.settings.revision + 1);
        assert_eq!(response.result.status, ActionStatus::Warning);
        assert_eq!(service.activity().len(), 1);
        assert!(matches!(
            response.settings.profiles.last().unwrap().scope,
            keyforge_config::ProfileScope::Global
        ));
    }

    #[test]
    fn legacy_device_scoped_modifier_remap_boots_as_global() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut settings = Settings {
            schema_version: 1,
            ..Settings::default()
        };
        let mut profile = Profile::new("독거미 AULA 84");
        profile.scope = ProfileScope::Device {
            conditions: ConditionGroup {
                operator: ConditionOperator::And,
                conditions: vec![MatchCondition::DeviceId {
                    operator: TextOperator::Contains,
                    value: "VID_3434&PID_01A0".into(),
                }],
            },
        };
        profile
            .rules
            .push(Rule::key_remap("ControlLeft", "MetaLeft"));
        settings.profiles = vec![profile];
        std::fs::write(&path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();

        let service = AppService::new(path, cfg!(windows)).unwrap();
        let bootstrap = service.bootstrap();
        #[cfg(windows)]
        {
            assert!(bootstrap.runtime.hook_installed);
            assert_eq!(bootstrap.runtime.engine_state, EngineState::Running);
        }
        let migrated = bootstrap.settings;
        assert_eq!(
            migrated.schema_version,
            keyforge_config::CURRENT_SCHEMA_VERSION
        );
        assert!(matches!(migrated.profiles[0].scope, ProfileScope::Global));
        assert!(matches!(
            &migrated.profiles[0].rules[0].action,
            Action::SendKeys { chord } if chord == &vec!["MetaLeft"]
        ));
    }

    #[test]
    fn close_to_tray_preference_is_live_and_shutdown_is_idempotent() {
        let dir = tempdir().unwrap();
        let service = AppService::new(dir.path().join("settings.json"), false).unwrap();
        let initial = service.bootstrap();
        assert!(service.close_to_tray());
        assert!(!service.start_minimized());

        let mut draft = initial.settings.clone();
        draft.preferences.close_to_tray = false;
        draft.preferences.start_minimized = true;
        service
            .save_and_apply(draft, initial.settings.revision)
            .unwrap();

        assert!(!service.close_to_tray());
        assert!(service.start_minimized());
        service.shutdown();
        service.shutdown();
    }
}

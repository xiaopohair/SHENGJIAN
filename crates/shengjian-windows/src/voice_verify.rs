//! Observe voice-tool microphone use through the public Windows ConsentStore.
//! Updates leave historical executable entries behind; enumeration order is
//! unrelated to the version that is currently recording.

use crate::ConnectionSnapshot;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::BOOL;
use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, HWND, LPARAM};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    REG_QWORD, REG_VALUE_TYPE,
};

const CONSENT_NONPACKAGED: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\microphone\\NonPackaged";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MicObservation {
    latest_start: u64,
    active: bool,
    entries: usize,
}

impl MicObservation {
    fn record(&mut self, start: u64, stop: u64) {
        self.latest_start = self.latest_start.max(start);
        self.active |= start > 0 && stop == 0;
        self.entries += 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MicResponse {
    Observed,
    NotObserved,
    Unknown,
}

impl MicResponse {
    /// 诊断日志用的开麦判据结果标记（`voice_verify ... mic=`）。
    pub(crate) fn as_log_str(self) -> &'static str {
        match self {
            MicResponse::Observed => "observed",
            MicResponse::NotObserved => "not_observed",
            MicResponse::Unknown => "unknown",
        }
    }

    /// 救回裁决用的词表（`voice_verify ... verdict=`）：开麦观测是唯一判据，
    /// 两种词表表达同一个结论——`observed` 即"已响应"，`not_observed` 即
    /// "确认未响应"（可救回），`unknown` 即"判定不出来"（不得推断）。
    pub(crate) fn verdict_log_str(self) -> &'static str {
        match self {
            MicResponse::Observed => "reacted",
            MicResponse::NotObserved => "not_reacted",
            MicResponse::Unknown => "unknown",
        }
    }
}

pub(crate) fn response_since(
    baseline: Option<MicObservation>,
    current: Option<MicObservation>,
) -> MicResponse {
    match (baseline, current) {
        (_, Some(current)) if current.active => MicResponse::Observed,
        (Some(base), Some(current)) if current.latest_start > base.latest_start => {
            MicResponse::Observed
        }
        (Some(base), Some(current))
            if current.entries >= base.entries && current.latest_start == base.latest_start =>
        {
            MicResponse::NotObserved
        }
        _ => MicResponse::Unknown,
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn read_qword(key: HKEY, name: &str) -> Option<u64> {
    let value = wide(name);
    let mut data = 0_u64;
    let mut size = std::mem::size_of::<u64>() as u32;
    let mut kind = REG_VALUE_TYPE::default();
    let result = unsafe {
        RegQueryValueExW(
            key,
            windows::core::PCWSTR(value.as_ptr()),
            None,
            Some(&mut kind),
            Some((&mut data as *mut u64).cast()),
            Some(&mut size),
        )
    };
    (result.0 == 0 && kind == REG_QWORD && size == 8).then_some(data)
}

/// 指定标记（ConsentStore 条目名子串，**须小写**）的麦克风观测：缺条目、条目
/// 不可读一律返回 None（调用方不得据此做任何推断）。
///
/// 标记由 `ime::mic_marker_for` 按工具给出：豆包=`doubao`（本机实测条目
/// `ImeService.exe` 路径含该片段，录音启停更新时间戳）、Vokie=`vokie`。
pub(crate) fn mic_observation_for(marker: &str) -> Option<MicObservation> {
    let subkey = wide(CONSENT_NONPACKAGED);
    let mut root = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(subkey.as_ptr()),
            None,
            KEY_READ,
            &mut root,
        )
    }
    .0 != 0
    {
        return None;
    }
    let mut index = 0;
    let mut observation = MicObservation::default();
    let mut complete = true;
    loop {
        let mut name = [0u16; 260];
        let mut len = name.len() as u32;
        let result = unsafe {
            RegEnumKeyExW(
                root,
                index,
                Some(windows::core::PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if result == ERROR_NO_MORE_ITEMS {
            break;
        }
        if result.0 != 0 {
            complete = false;
            break;
        }
        index += 1;
        let entry = String::from_utf16_lossy(&name[..len as usize]);
        if !entry.to_ascii_lowercase().contains(marker) {
            continue;
        }
        let mut key = HKEY::default();
        let entry_wide = wide(&entry);
        if unsafe {
            RegOpenKeyExW(
                root,
                windows::core::PCWSTR(entry_wide.as_ptr()),
                None,
                KEY_READ,
                &mut key,
            )
        }
        .0 != 0
        {
            complete = false;
            continue;
        }
        let start = read_qword(key, "LastUsedTimeStart");
        let stop = read_qword(key, "LastUsedTimeStop");
        unsafe {
            let _ = RegCloseKey(key);
        }
        match (start, stop) {
            (Some(start), Some(stop)) => observation.record(start, stop),
            _ => complete = false,
        }
    }
    unsafe {
        let _ = RegCloseKey(root);
    }
    (complete && observation.entries > 0).then_some(observation)
}

/// 连续"未响应"计数（跨按下累计；任一按下判为 Observed 即归零）。
static IME_HEAL_STEPS: AtomicU32 = AtomicU32::new(0);

/// 连续救回上限（防循环的行为卫生上限；用户每重按一次至多触发一次救回）。
const IME_HEAL_STEP_CAP: u32 = 4;

/// EnumWindows 回调：采集"替身窗口"候选（经由 LPARAM 传出）。
unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let found = &mut *(lparam.0 as *mut Vec<HWND>);
    found.push(hwnd);
    BOOL(1)
}

/// 程序化"焦点往返"（2026-10-10 真机验证，替换步进方案）：**不改变前台窗口、
/// 不切换任何输入法**——借目标线程里的替身窗口，让前台窗口收到一对
/// `WM_KILLFOCUS/WM_SETFOCUS`，使其重绑输入法上下文；僵死态的直达解药。
///
/// 为什么是它：会话级切换（`TF_IPPMF_FORSESSION`）够不到"窗口自己的输入法"；
/// 通知类消息（`WM_INPUTLANGCHANGE` / `WM_INPUTLANGCHANGEREQUEST`）实测均无效；
/// 用户手动"点走再点回"有效，本函数即其最小等价（真机：僵死中 bounce →
/// 下一次按下 `mic=observed`）。
///
/// 有界返回，只输出诊断片段供 `voice_heal` 日志；不做重试。
pub(crate) fn focus_bounce_foreground() -> String {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetForegroundWindow, GetWindowThreadProcessId,
    };
    unsafe {
        let target = GetForegroundWindow();
        if target.0.is_null() {
            return "target=none".to_owned();
        }
        let target_thread = GetWindowThreadProcessId(target, None);
        let current_thread = GetCurrentThreadId();
        let mut windows: Vec<HWND> = Vec::new();
        let _ = EnumWindows(
            Some(collect_window),
            LPARAM(&mut windows as *mut _ as isize),
        );
        let attached = AttachThreadInput(current_thread, target_thread, true);
        if !attached.as_bool() {
            return format!("target=0x{:X} attached=false", target.0 as usize);
        }
        // 替身窗口必须在目标线程里，且 SetFocus 成功；一个失败换下一个。
        let mut kicker: Option<HWND> = None;
        for hwnd in windows.iter().copied() {
            if hwnd == target || GetWindowThreadProcessId(hwnd, None) != target_thread {
                continue;
            }
            if SetFocus(Some(hwnd)).is_ok() {
                kicker = Some(hwnd);
                break;
            }
        }
        if kicker.is_none() {
            // 无可用替身：退化为直接摘焦点（底层调用仍会发生）。
            let _ = SetFocus(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
        let restored = SetFocus(Some(target)).is_ok();
        let detached = AttachThreadInput(current_thread, target_thread, false).as_bool();
        format!(
            "target=0x{:X} attached=true kicker=0x{:X} restored={restored} detached={detached}",
            target.0 as usize,
            kicker.map(|hwnd| hwnd.0 as usize).unwrap_or(0)
        )
    }
}

/// 自动救回的上下文：按下目标工具有可切换的输入法目标时携带。
pub(crate) struct ImeHealContext {
    pub state: Arc<Mutex<ConnectionSnapshot>>,
    /// 用户选的输入工具的行为类别（救回第 2 档要对齐它对应的输入法）。
    pub tool: crate::voice_tool::VoiceToolKind,
}

/// 救回动作档位（2026-10-28，逐级升级）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealAction {
    /// 第 1 档：只做焦点往返（不切输入法、不改前台窗口，零副作用）。
    Bounce,
    /// 第 2 档起：先对齐目标输入法（强制切一次），再做焦点往返。
    AlignThenBounce,
    /// 到上限：停手，等用户下一次按下。
    Stop,
}

/// 档位选择（纯函数，单测覆盖）：首次最轻，之后升级，到 `IME_HEAL_STEP_CAP` 停。
fn heal_action_for_step(step: u32) -> HealAction {
    if step >= IME_HEAL_STEP_CAP {
        HealAction::Stop
    } else if step == 0 {
        HealAction::Bounce
    } else {
        HealAction::AlignThenBounce
    }
}

/// 是否执行自动救回（纯函数，单测覆盖）：必须"**确认**未响应"才动手。
///
/// 观测不可用（`Unknown`，如该输入法不写 ConsentStore）绝不触发——拿不到证据
/// 不等于没响应，据此动作只会把进行中的听写拆掉。
fn should_heal(verdict: MicResponse, eligible: bool) -> bool {
    eligible && verdict == MicResponse::NotObserved
}

/// 有界等待语音会话结束（结束才注入，避免与按住中的和弦叠加）。
fn wait_session_end(state: &Arc<Mutex<ConnectionSnapshot>>, budget_ms: u64) -> bool {
    let started = std::time::Instant::now();
    loop {
        let idle = {
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.voice_state != shengjian_domain::VoiceSessionState::Streaming
        };
        if idle {
            return true;
        }
        if started.elapsed().as_millis() as u64 >= budget_ms {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// 每次语音按下的"输入法是否真的开麦"验证（2026-10-09 Andy：日志需要增加）。
///
/// 在固定延迟点读回 ConsentStore 观测，与按下前的基线比对，落
/// `voice_verify ... mic=observed|not_observed|unknown`。
/// `observed` = 输入法在按下后确实开始/持续录音（语音条被拉起的客观旁证）；
/// `unknown` = 观测不可用，不得据此推断（如该输入法不写 ConsentStore）。
///
/// 2026-10-10 起附带**自动救回**（直达、用户无感）：两轮判据均确认未响应 →
/// 等会话结束后对前台窗口做一次程序化"焦点往返"（`focus_bounce_foreground`，
/// 不切换输入法、不改前台窗口）。恢复（observed）即计数归零；连续未恢复
/// 达到 cap 上限后停止继续动作（防循环）。
///
/// 2026-10-28 追加 F5 三判据（现场：`mic=not_observed` 的按下里抑制器一条
/// F5 边沿都收不到，而宿主当时是活的；日志无法区分"语音键的键盘报告没进
/// OS"与"进了 OS 但被我们的钩子绕过"）：
/// - `f5_edges`：本次按住期间抑制器收到的 DOWN 边沿数（相对按下前基线）；
/// - `f5_leaked`：其中被放行进 OS 的条数（>0 即和弦会被目标按"额外按键"拒绝）；
/// - `f5_key_down`：`GetAsyncKeyState(F5)` 的 OS 侧键态（不受本进程钩子影响）。
/// 三者组合的读法见 `Testing/WindowsVoiceF5Probe.md`。
///
/// 2026-10-28 同轮：行里同时落 `verdict=`（救回裁决词表，与 `mic=` 同一判据）；
/// 救回按 `HealAction` 逐级升级（第 1 档只焦点往返，第 2 档起强制对齐目标
/// 输入法）。
pub(crate) fn spawn_mic_verify(
    session: u64,
    tool: &'static str,
    marker: &'static str,
    baseline: Option<MicObservation>,
    f5_baseline: crate::key_suppressor::F5Snapshot,
    heal: Option<ImeHealContext>,
) {
    const SAMPLES_MS: [u64; 2] = [800, 2500];
    let _ = std::thread::Builder::new()
        .name("shengjian-mic-verify".to_owned())
        .spawn(move || {
            let started = std::time::Instant::now();
            let mut verdict = MicResponse::Unknown;
            for delay in SAMPLES_MS {
                let elapsed = started.elapsed().as_millis() as u64;
                if elapsed < delay {
                    std::thread::sleep(std::time::Duration::from_millis(delay - elapsed));
                }
                verdict = response_since(baseline, mic_observation_for(marker));
                let f5 = crate::key_suppressor::f5_snapshot().delta_since(f5_baseline);
                crate::ble::gatt_note(format!(
                    "voice_verify session={session} tool={tool} marker={marker} at_ms={} mic={} verdict={} f5_edges={} f5_leaked={} f5_key_down={}",
                    started.elapsed().as_millis(),
                    verdict.as_log_str(),
                    verdict.verdict_log_str(),
                    f5.edges,
                    f5.leaked,
                    if crate::key_suppressor::f5_key_down_in_os() {
                        "true"
                    } else {
                        "false"
                    },
                ));
            }
            if verdict != MicResponse::NotObserved {
                // 被唤起过（或观测不足以下结论）：救回计数归零，且绝不动作。
                IME_HEAL_STEPS.store(0, Ordering::Relaxed);
            }
            let eligible = heal.is_some();
            if !should_heal(verdict, eligible) {
                return;
            }
            let Some(heal) = heal else { return };
            if !wait_session_end(&heal.state, 6000) {
                crate::ble::gatt_note(format!(
                    "voice_heal session={session} tool={tool} action=focus_bounce skipped=session_active"
                ));
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(350));
            // 动作前再裁决一次：等会话结束的这段时间里输入法可能才被拉起
            // （用户一直按着）。迟到的正面证据必须否决动作，否则会把刚起来的
            // 会话拆掉（10-20 教训）。
            let recheck = response_since(baseline, mic_observation_for(marker));
            if recheck == MicResponse::Observed {
                IME_HEAL_STEPS.store(0, Ordering::Relaxed);
                crate::ble::gatt_note(format!(
                    "voice_heal session={session} tool={tool} action=focus_bounce skipped=reacted_late"
                ));
                return;
            }
            let steps = IME_HEAL_STEPS.load(Ordering::Relaxed);
            let action = heal_action_for_step(steps);
            if action == HealAction::Stop {
                crate::ble::gatt_note(format!(
                    "voice_heal session={session} tool={tool} action=focus_bounce skipped=cap steps={steps} cap={IME_HEAL_STEP_CAP}"
                ));
                return;
            }
            if crate::ime::foreground_is_self() {
                crate::ble::gatt_note(format!(
                    "voice_heal session={session} tool={tool} action=focus_bounce skipped=self_foreground"
                ));
                return;
            }
            // 第 2 档起先对齐目标输入法：应用侧 `already_active` 读的是本进程会话，
            // 看不见目标窗口（2026-10-28 现场：`last_switch_age_ms=never` 全程没切过），
            // 所以这里强制切一次，让目标窗口的会话绑回用户选的输入法。
            if action == HealAction::AlignThenBounce {
                let aligned = crate::ime::heal_target_ime(heal.tool);
                crate::ble::gatt_note(format!(
                    "voice_heal session={session} tool={tool} action=ime_align step={} outcome={}",
                    steps + 1,
                    match &aligned {
                        Ok(activation) => activation.log_token(),
                        Err(_) => "failed",
                    },
                ));
            }
            let outcome = focus_bounce_foreground();
            IME_HEAL_STEPS.fetch_add(1, Ordering::Relaxed);
            crate::ble::gatt_note(format!(
                "voice_heal session={session} tool={tool} action=focus_bounce step={} cap={} {outcome}",
                IME_HEAL_STEPS.load(Ordering::Relaxed),
                IME_HEAL_STEP_CAP,
            ));
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stopped(start: u64) -> MicObservation {
        let mut result = MicObservation::default();
        result.record(start, start + 1);
        result
    }

    /// 救回判据必须是"**确认**未响应"：观测不可用（Unknown）绝不动作——
    /// 否则不写 ConsentStore 的输入法每按一次都会触发一次对齐动作（无谓打扰）。
    #[test]
    fn should_heal_only_on_a_confirmed_not_observed_verdict() {
        assert!(!should_heal(MicResponse::Observed, true));
        assert!(should_heal(MicResponse::NotObserved, true));
        assert!(!should_heal(MicResponse::NotObserved, false));
        assert!(!should_heal(MicResponse::Unknown, true));
    }

    /// 2026-10-28：救回动作必须逐级升级——首次只做零副作用的焦点往返，
    /// 同一目标再次失败才动输入法（切换 + 焦点往返），到上限停手。
    /// 理由：切换会让目标窗口重绑输入法上下文（Chromium 系可能整页重绘），
    /// 不能作为每次失败的第一反应。
    #[test]
    fn heal_action_escalates_from_bounce_to_align_then_stops() {
        assert_eq!(heal_action_for_step(0), HealAction::Bounce);
        assert_eq!(heal_action_for_step(1), HealAction::AlignThenBounce);
        assert_eq!(heal_action_for_step(2), HealAction::AlignThenBounce);
        assert_eq!(heal_action_for_step(IME_HEAL_STEP_CAP), HealAction::Stop);
        assert_eq!(
            heal_action_for_step(IME_HEAL_STEP_CAP + 1),
            HealAction::Stop
        );
    }

    /// 2026-10-28：救回动作执行前必须**再裁决一次**——按下后 2.5 秒判"未响应"、
    /// 用户又一直按着时，输入法可能在这之后才被拉起；此时再做焦点往返/切换
    /// 会把刚起来的会话拆掉（10-20 教训）。迟到的正面证据必须否决动作。
    #[test]
    fn late_positive_evidence_cancels_a_pending_heal() {
        let baseline = stopped(10);
        // 采样时未响应（时间戳未前进）→ 可以救。
        assert!(should_heal(
            response_since(Some(baseline), Some(stopped(10))),
            true
        ));
        // 动作前再裁决：新的录音开始 → 放弃动作。
        assert!(!should_heal(
            response_since(Some(baseline), Some(stopped(20))),
            true
        ));
    }

    #[test]
    fn mic_response_log_tokens_are_distinct_and_stable() {
        assert_eq!(MicResponse::Observed.as_log_str(), "observed");
        assert_eq!(MicResponse::NotObserved.as_log_str(), "not_observed");
        assert_eq!(MicResponse::Unknown.as_log_str(), "unknown");
        assert_ne!(
            MicResponse::Observed.as_log_str(),
            MicResponse::NotObserved.as_log_str()
        );
    }

    /// `verdict=` 与 `mic=` 是同一判据的两种词表：三个取值互不相同且一一对应，
    /// 日志消费方按任一词表归因都得到同一个结论。
    #[test]
    fn verdict_tokens_map_one_to_one_onto_mic_responses() {
        assert_eq!(MicResponse::Observed.verdict_log_str(), "reacted");
        assert_eq!(MicResponse::NotObserved.verdict_log_str(), "not_reacted");
        assert_eq!(MicResponse::Unknown.verdict_log_str(), "unknown");
        assert_ne!(
            MicResponse::Observed.verdict_log_str(),
            MicResponse::NotObserved.verdict_log_str()
        );
        assert_ne!(
            MicResponse::Unknown.verdict_log_str(),
            MicResponse::NotObserved.verdict_log_str()
        );
    }

    #[test]
    fn historical_versions_do_not_hide_current_recording() {
        let mut baseline = MicObservation::default();
        for start in [10, 20, 30, 40, 50, 60, 70] {
            baseline.record(start, start + 1);
        }
        let mut current = MicObservation::default();
        for start in [10, 20, 30, 40, 50, 60] {
            current.record(start, start + 1);
        }
        current.record(80, 0);
        assert_eq!(
            response_since(Some(baseline), Some(current)),
            MicResponse::Observed
        );
        let mut reversed = MicObservation::default();
        reversed.record(80, 0);
        for start in [60, 50, 40, 30, 20, 10] {
            reversed.record(start, start + 1);
        }
        assert_eq!(current, reversed);
    }

    #[test]
    fn active_recording_is_not_retried_even_if_baseline_already_contains_start() {
        let mut active = stopped(10);
        active.active = true;
        assert_eq!(
            response_since(Some(active), Some(active)),
            MicResponse::Observed
        );
        assert_eq!(response_since(None, Some(active)), MicResponse::Observed);
    }

    #[test]
    fn new_completed_recording_is_a_response() {
        assert_eq!(
            response_since(Some(stopped(10)), Some(stopped(20))),
            MicResponse::Observed
        );
    }

    #[test]
    fn unchanged_inactive_recording_allows_recovery() {
        assert_eq!(
            response_since(Some(stopped(10)), Some(stopped(10))),
            MicResponse::NotObserved
        );
    }

    #[test]
    fn missing_or_regressed_observations_do_not_authorize_recovery() {
        assert_eq!(response_since(None, None), MicResponse::Unknown);
        assert_eq!(
            response_since(Some(stopped(10)), None),
            MicResponse::Unknown
        );
        assert_eq!(
            response_since(None, Some(stopped(10))),
            MicResponse::Unknown
        );
        assert_eq!(
            response_since(Some(stopped(20)), Some(stopped(10))),
            MicResponse::Unknown
        );
    }
}

//! macOS 原生通知桥（UNUserNotificationCenter）
//!
//! 归属于统一的 `platform::macos` 原生层，避免 Objective-C framework 调用散落在 API 层。
//!
//! tauri-plugin-notification 经由 notify-rust → mac-notification-sys 投递通知，
//! 底层是 `objc/notify.m` 的 `NSUserNotificationCenter`（旧 API），该 API 已在
//! macOS 27 移除：注册静默失败，且插件内 `let _ = notification.show()` 把错误
//! 完全吞掉，调用方只能得到假的 `Ok(())`。
//!
//! 这里改用 UNUserNotificationCenter（macOS 10.14+ 现代 API），并把真实错误
//! 抛回调用方。前置条件：应用必须经过有效签名（Developer ID / Apple Development），
//! 否则系统仍拒绝注册（macOS 26+ 的要求）。

use std::panic::AssertUnwindSafe;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::exception::catch;
use objc2::runtime::Bool;
use objc2_foundation::{NSError, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent,
    UNNotificationRequest, UNNotificationSettings, UNNotificationSound, UNUserNotificationCenter,
};

use crate::error::{Result, VoloError};

/// 等待系统回调的最长时间。对于已发起的通知提交，回调缺失是结果未知，
/// 不是成功，也不是可以无条件重试的失败。
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(2);

fn ns_error_message(err: *mut NSError) -> Option<String> {
    if err.is_null() {
        return None;
    }
    let description = unsafe { (*err).localizedDescription() };
    Some(description.to_string())
}

/// 包装 ObjC FFI 入口，捕获系统直接 raise 的 NSException。
///
/// 未有效签名的进程调用 UNUserNotificationCenter（macOS 26+ 要求签名）
/// 会在调用点直接抛异常（abort 前可被 objc2 的 exception 桥捕获），
/// 这里把它映射为可读的 VoloError，而不是让进程 Abort trap。
fn catch_objc<R>(f: impl FnOnce() -> R) -> Result<R> {
    match catch(AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(exc) => Err(VoloError::Other(format!(
            "macOS 通知接口被系统拒绝（未签名或环境不支持）: {}",
            exc.map(|e| e.to_string())
                .unwrap_or_else(|| "未知 NSException".to_string())
        ))),
    }
}

/// 当前通知授权状态（真实系统状态）。
///
/// 返回值：`notDetermined` / `denied` / `authorized` / `provisional` / `ephemeral`。
pub fn authorization_status() -> Result<&'static str> {
    let center = catch_objc(UNUserNotificationCenter::currentNotificationCenter)?;
    let (tx, rx) = mpsc::channel();
    let block: RcBlock<dyn Fn(NonNull<UNNotificationSettings>)> =
        RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
            let status = unsafe { settings.as_ref() }.authorizationStatus();
            let _ = tx.send(status);
        });
    catch_objc(|| center.getNotificationSettingsWithCompletionHandler(&block))?;
    let status = rx
        .recv_timeout(CALLBACK_TIMEOUT)
        .map_err(|_| VoloError::Other("读取 macOS 通知授权状态超时".to_string()))?;
    Ok(match status {
        UNAuthorizationStatus::NotDetermined => "notDetermined",
        UNAuthorizationStatus::Denied => "denied",
        UNAuthorizationStatus::Authorized => "authorized",
        UNAuthorizationStatus::Provisional => "provisional",
        UNAuthorizationStatus::Ephemeral => "ephemeral",
        _ => "unknown",
    })
}

/// 未授权时主动申请。macOS 对已签名应用直接授予，无系统弹窗；
/// 被拒绝时返回明确错误，引导用户去系统设置。
fn ensure_authorized() -> Result<()> {
    match authorization_status()? {
        "authorized" | "provisional" | "ephemeral" => Ok(()),
        "denied" => Err(VoloError::PermissionDenied(
            "Volo 通知被系统拒绝：请打开 系统设置 → 通知 → Volo，开启「允许通知」".to_string(),
        )),
        _ => {
            let center = catch_objc(UNUserNotificationCenter::currentNotificationCenter)?;
            let options = UNAuthorizationOptions::Alert
                | UNAuthorizationOptions::Sound
                | UNAuthorizationOptions::Badge;
            let (tx, rx) = mpsc::channel();
            let block: RcBlock<dyn Fn(Bool, *mut NSError)> =
                RcBlock::new(move |granted: Bool, err: *mut NSError| {
                    let outcome = if granted.as_bool() {
                        Ok(())
                    } else {
                        Err(ns_error_message(err)
                            .unwrap_or_else(|| "系统拒绝了通知授权".to_string()))
                    };
                    let _ = tx.send(outcome);
                });
            catch_objc(|| {
                center.requestAuthorizationWithOptions_completionHandler(options, &block)
            })?;
            rx.recv_timeout(CALLBACK_TIMEOUT)
                .map_err(|_| VoloError::Other("macOS 通知授权申请超时".to_string()))?
                .map_err(VoloError::Other)
        }
    }
}

/// 提交通知请求；只有系统回调确认成功才返回 Ok（不保证通知可见）。
/// 回调超时/断开时状态未知，调用方不得自动重试。
pub fn send(title: &str, body: &str) -> Result<()> {
    ensure_authorized()?;

    let center = catch_objc(UNUserNotificationCenter::currentNotificationCenter)?;
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str(body));
    content.setSound(Some(&UNNotificationSound::defaultSound()));

    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(&uuid::Uuid::new_v4().to_string()),
        &content,
        None,
    );

    let (tx, rx) = mpsc::sync_channel(1);
    let block: RcBlock<dyn Fn(*mut NSError)> = RcBlock::new(move |err: *mut NSError| {
        let _ = tx.try_send(ns_error_message(err));
    });
    // The call may have reached the OS before an exception; conservatively
    // classify an exception during submission (not authorization) as unknown.
    center_add_request(&center, &request, &block)
        .map_err(|error| VoloError::OutcomeUnknown(format!("macOS 通知提交异常: {error}")))?;
    finish_submission(rx.recv_timeout(CALLBACK_TIMEOUT))
}

fn finish_submission(
    result: std::result::Result<Option<String>, mpsc::RecvTimeoutError>,
) -> Result<()> {
    match result {
        Ok(None) => Ok(()),
        Ok(Some(message)) => Err(VoloError::Other(format!("macOS 通知投递失败: {message}"))),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(VoloError::OutcomeUnknown("macOS 通知提交回调超时".into()))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(VoloError::OutcomeUnknown("macOS 通知提交回调断开".into()))
        }
    }
}

/// 投递请求同样是系统可能直接 raise 异常的入口（未签名进程），单独包装。
fn center_add_request(
    center: &UNUserNotificationCenter,
    request: &UNNotificationRequest,
    block: &RcBlock<dyn Fn(*mut NSError)>,
) -> Result<()> {
    catch_objc(|| center.addNotificationRequest_withCompletionHandler(request, Some(block)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 授权状态标签必须与 UNAuthorizationStatus 原始值一一对应，
    /// renderer 依赖这些字符串渲染通知权限卡片。
    #[test]
    fn authorization_status_labels_match_raw_values() {
        assert_eq!(UNAuthorizationStatus::NotDetermined.0, 0);
        assert_eq!(UNAuthorizationStatus::Denied.0, 1);
        assert_eq!(UNAuthorizationStatus::Authorized.0, 2);
        assert_eq!(UNAuthorizationStatus::Provisional.0, 3);
        assert_eq!(UNAuthorizationStatus::Ephemeral.0, 4);
    }

    #[test]
    fn only_a_successful_system_callback_confirms_submission() {
        assert!(finish_submission(Ok(None)).is_ok());
        assert!(matches!(
            finish_submission(Ok(Some("rejected".into()))),
            Err(VoloError::Other(_))
        ));
        assert!(matches!(
            finish_submission(Err(mpsc::RecvTimeoutError::Timeout)),
            Err(VoloError::OutcomeUnknown(_))
        ));
        assert!(matches!(
            finish_submission(Err(mpsc::RecvTimeoutError::Disconnected)),
            Err(VoloError::OutcomeUnknown(_))
        ));
    }

    #[test]
    fn late_callback_does_not_turn_unknown_into_success() {
        let (tx, rx) = mpsc::sync_channel(1);
        let result = finish_submission(rx.recv_timeout(Duration::ZERO));
        assert!(matches!(result, Err(VoloError::OutcomeUnknown(_))));
        drop(rx);
        // A late OS callback cannot block or change the returned outcome.
        assert!(tx.try_send(None).is_err());
    }

    /// 引导/投递的超时阈值必须短于后台 Workflow 对单步的时间预算，
    /// 避免通知步骤拖垮整个 Automation 执行。
    #[test]
    fn callback_timeout_is_bounded() {
        assert!(CALLBACK_TIMEOUT <= Duration::from_secs(5));
    }
}

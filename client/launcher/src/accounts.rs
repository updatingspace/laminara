use laminara_core::config::SelectedAccount;
use laminara_core::proto::api::v1::AccountPolicy;
use std::sync::Arc;

use crate::auth::AuthStatus;
use crate::setup::AppState;

pub(crate) fn check_capacity(
    policy: &AccountPolicy,
    accounts: &[SelectedAccount],
    uuid: &str,
) -> Result<(), String> {
    if policy.multi_account
        && accounts.len() >= policy.max_accounts as usize
        && !accounts.iter().any(|account| account.uuid == uuid)
    {
        return Err(format!(
            "Можно сохранить не больше {} аккаунтов. Выйди из одного из них.",
            policy.max_accounts
        ));
    }
    Ok(())
}

const MOST_ACCOUNTS: u32 = 20;

/// Each account is a separate confirmed login, so several are always allowed.
pub(crate) fn policy() -> AccountPolicy {
    AccountPolicy {
        multi_account: true,
        max_accounts: MOST_ACCOUNTS,
    }
}

pub(crate) async fn require_idle(state: &AppState) -> Result<(), String> {
    crate::commands::refuse_while_syncing(state)?;
    crate::commands::refuse_while_playing(state).await?;
    Ok(())
}

pub(crate) async fn forget(state: &AppState, uuid: &str) -> Result<(), String> {
    for endpoint in &state.core.config().endpoints {
        state
            .auth
            .clear_account(&endpoint.id, uuid)
            .await
            .map_err(|error| {
                tracing::warn!("account secret removal failed: {error}");
                "Не удалось удалить сохранённый вход из хранилища системы. Попробуй позже."
                    .to_string()
            })?;
    }
    state
        .core
        .forget_account(uuid)
        .map_err(|_| "Не удалось сохранить список аккаунтов".to_string())
}

pub async fn switch_account(state: &Arc<AppState>, uuid: String) -> Result<AuthStatus, String> {
    let _operation = state.auth.operation.lock().await;
    require_idle(state).await?;
    if state.auth.status().uuid.as_deref() == Some(&uuid) {
        return Ok(state.auth.status());
    }
    let account = state
        .core
        .saved_accounts()
        .into_iter()
        .find(|account| account.uuid == uuid)
        .ok_or("Аккаунт больше не сохранён")?;
    crate::commands::restore_account(state, account, true).await
}

pub async fn remove_account(state: &AppState, uuid: String) -> Result<AuthStatus, String> {
    let _operation = state.auth.operation.lock().await;
    require_idle(state).await?;
    let _account = state
        .core
        .saved_accounts()
        .into_iter()
        .find(|account| account.uuid == uuid)
        .ok_or("Аккаунт больше не сохранён")?;
    forget(state, &uuid).await?;
    if state.auth.status().uuid.as_deref() == Some(&uuid) {
        state.auth.clear_session();
        state.core.sign_out();
        *state.face.lock().await = None;
        crate::console::lock(&state.game_log).begin("");
    }
    Ok(state.auth.status())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowering_limit_blocks_new_accounts_but_allows_reauthentication() {
        let accounts = ["alice", "bob"].map(|uuid| SelectedAccount {
            endpoint_id: "main".into(),
            uuid: uuid.into(),
            name: uuid.into(),
        });
        for limit in [1, 2] {
            let policy = AccountPolicy {
                multi_account: true,
                max_accounts: limit,
            };
            assert!(check_capacity(&policy, &accounts, "alice").is_ok());
            assert!(check_capacity(&policy, &accounts, "bob").is_ok());
            assert!(check_capacity(&policy, &accounts, "eve").is_err());
        }
        assert!(
            check_capacity(
                &AccountPolicy {
                    multi_account: true,
                    max_accounts: 3
                },
                &accounts,
                "eve"
            )
            .is_ok()
        );
    }
}

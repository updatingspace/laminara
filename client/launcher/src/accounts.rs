use laminara_core::config::SelectedAccount;
use laminara_core::identity::{IssuedAccount, LoginIntent, valid_opaque_id};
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
            "Для одного UpdSpace ID доступно не больше {} персонажей.",
            policy.max_accounts
        ));
    }
    Ok(())
}

const MOST_ACCOUNTS: u32 = 3;

/// The service enforces this limit across all devices.
pub(crate) fn policy() -> AccountPolicy {
    AccountPolicy {
        multi_account: true,
        max_accounts: MOST_ACCOUNTS,
    }
}

fn owner(account: &SelectedAccount) -> Option<&str> {
    account.owner_id.as_deref().filter(|id| valid_opaque_id(id))
}

fn visible_for(accounts: Vec<SelectedAccount>, active: &str) -> Vec<SelectedAccount> {
    let Some(current) = accounts.iter().find(|account| account.uuid == active) else {
        return Vec::new();
    };
    // Neither two missing owner IDs nor two matching nicknames prove ownership.
    let endpoint = current.endpoint_id.clone();
    let scope = owner(current).map(str::to_owned);
    accounts
        .into_iter()
        .filter(|account| {
            account.endpoint_id == endpoint
                && (account.uuid == active
                    || scope
                        .as_deref()
                        .is_some_and(|id| owner(account) == Some(id)))
        })
        .collect()
}

pub fn visible(state: &AppState) -> Vec<SelectedAccount> {
    let Some((_, active, _)) = state.auth.identity() else {
        return Vec::new();
    };
    visible_for(state.core.saved_accounts(), &active)
}

pub fn needs_confirmation(state: &AppState) -> bool {
    state
        .core
        .config()
        .selected_account
        .as_ref()
        .and_then(owner)
        .is_none()
}

pub fn validate_login(
    active: Option<&SelectedAccount>,
    saved: &[SelectedAccount],
    issued: &IssuedAccount,
    intent: LoginIntent,
) -> Result<(), String> {
    let Some(id) = issued.owner_id.as_deref().filter(|id| valid_opaque_id(id)) else {
        return Err(
            "Не удалось подтвердить владельца персонажа. Обнови лаунчер или повтори вход позже."
                .into(),
        );
    };
    if let Some(current) = active {
        if owner(current).is_some_and(|current_id| current_id != id)
            || (intent == LoginIntent::SignIn && current.uuid != issued.uuid)
        {
            return Err(
                "Подтверди текущий UpdSpace ID. Для смены учётной записи сначала выйди из неё."
                    .into(),
            );
        }
    }
    if intent == LoginIntent::AddAccount && active.and_then(owner) != Some(id) {
        return Err("Сначала подтверди вход в текущий UpdSpace ID.".into());
    }
    let characters: Vec<_> = saved
        .iter()
        .filter(|account| owner(account) == Some(id))
        .cloned()
        .collect();
    check_capacity(&policy(), &characters, &issued.uuid)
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
    let account = visible(state)
        .into_iter()
        .find(|account| account.uuid == uuid)
        .ok_or("Персонаж недоступен для текущего UpdSpace ID")?;
    crate::commands::restore_account(state, account, true)
        .await
        .map_err(|failure| failure.message)
}

pub async fn remove_account(state: &AppState, uuid: String) -> Result<AuthStatus, String> {
    let _operation = state.auth.operation.lock().await;
    require_idle(state).await?;
    let _account = visible(state)
        .into_iter()
        .find(|account| account.uuid == uuid)
        .ok_or("Персонаж недоступен для текущего UpdSpace ID")?;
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

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn account(uuid: &str, owner: Option<&str>) -> SelectedAccount {
        SelectedAccount {
            uuid: uuid.into(),
            name: uuid.into(),
            endpoint_id: "main".into(),
            owner_id: owner.map(str::to_owned),
        }
    }

    #[test]
    fn legacy_accounts_are_isolated_until_confirmed() {
        let legacy = account("one", None);
        let sibling = account("three", Some(A));
        let mut saved = vec![
            legacy.clone(),
            account("two", None),
            sibling.clone(),
            account("four", Some(B)),
        ];
        assert_eq!(visible_for(saved.clone(), "one"), vec![legacy.clone()]);
        assert_eq!(visible_for(saved.clone(), "three"), vec![sibling.clone()]);
        assert!(visible_for(saved.clone(), "unknown").is_empty());
        let mut issued = IssuedAccount {
            uuid: "one".into(),
            nickname: "One".into(),
            owner_id: Some(A.into()),
        };
        assert!(validate_login(Some(&legacy), &saved, &issued, LoginIntent::AddAccount).is_err());
        assert!(validate_login(Some(&legacy), &saved, &issued, LoginIntent::SignIn).is_ok());
        saved[0].owner_id = Some(A.into());
        assert_eq!(
            visible_for(saved.clone(), "one"),
            vec![saved[0].clone(), sibling]
        );
        issued.uuid = "new".into();
        assert!(validate_login(Some(&saved[0]), &saved, &issued, LoginIntent::SignIn).is_err());
        assert!(validate_login(Some(&saved[0]), &saved, &issued, LoginIntent::AddAccount).is_ok());
        issued.owner_id = Some(B.into());
        assert!(validate_login(Some(&saved[0]), &saved, &issued, LoginIntent::AddAccount).is_err());
        assert!(validate_login(None, &saved, &issued, LoginIntent::AddAccount).is_err());
        assert!(validate_login(None, &saved, &issued, LoginIntent::SignIn).is_ok());
    }

    #[test]
    fn lowering_limit_blocks_new_accounts_but_allows_reauthentication() {
        let accounts = ["alice", "bob"].map(|uuid| SelectedAccount {
            owner_id: None,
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

//! Presets, switches and memory advice.

use std::collections::HashSet;

use laminara_core::features::{self, FeatureSelection};
use laminara_core::proto::core::v1::{FeatureGroup, FeatureModel, FeatureOption, SelectionType};

pub const SHADERS: u8 = 1 << 4;
const HORIZON: u8 = 1 << 5;
pub const BALANCE: u8 = 0b111;

/// Switches in bit order. The id is the option id in the build profile.
pub const TOGGLES: [(&str, &str); 7] = [
    ("minimap", "Миникарта"),
    ("mousetweaks", "Быстрая раскладка вещей"),
    ("animations", "Анимации персонажей"),
    ("skins3d", "Объёмные детали скина"),
    ("iris", "Шейдеры"),
    ("horizons", "Дальний горизонт"),
    ("ambient", "Звуки природы"),
];

pub const COMFORT: [usize; 3] = [0, 1, 6];
pub const GRAPHICS: [usize; 4] = [2, 3, 5, 4];

pub struct Preset {
    pub name: &'static str,
    pub detail: &'static str,
    pub bits: u8,
}

pub const PRESETS: [Preset; 4] = [
    Preset {
        name: "Экономия",
        detail: "Только ускорение",
        bits: 0,
    },
    Preset {
        name: "Баланс",
        detail: "Карта и анимации",
        bits: BALANCE,
    },
    Preset {
        name: "Детализация",
        detail: "Шейдеры и объём",
        bits: 0b1_1111,
    },
    Preset {
        name: "Панорама",
        detail: "Дальний горизонт",
        bits: 0b11_1111,
    },
];

/// Design estimates, used until the catalogue sends measured values.
pub const DEFAULT_MEMORY: [u32; 4] = [4, 5, 6, 8];
pub const PLAIN_MEMORY: [u32; 1] = [2];

pub fn preset_of(bits: u8) -> Option<usize> {
    PRESETS.iter().position(|preset| preset.bits == bits)
}

/// How much this computer can give away without starving the system.
pub fn budget(installed: u32) -> u32 {
    let reserve = installed.div_ceil(4).max(3);
    installed.saturating_sub(reserve).max(1)
}

pub fn minimum(memory: &[u32], bits: u8) -> u32 {
    let index = if bits & HORIZON != 0 {
        3
    } else if bits & SHADERS != 0 {
        2
    } else {
        usize::from(bits != 0)
    };
    memory
        .get(index)
        .or_else(|| memory.first())
        .copied()
        .unwrap_or(PLAIN_MEMORY[0])
}

pub fn suggested(memory: &[u32], bits: u8, installed: u32) -> u32 {
    minimum(memory, bits).min(budget(installed))
}

pub fn warning(memory: &[u32], bits: u8, installed: u32, amount: u32) -> &'static str {
    if amount > budget(installed) {
        "Системе и другим программам может не хватить памяти. Игра может зависать или закрыться."
    } else if amount < minimum(memory, bits) {
        "Игре может не хватить памяти. Возможны рывки и долгая загрузка мира."
    } else {
        ""
    }
}

pub fn hint(memory: &[u32], bits: u8, installed: u32) -> String {
    let least = minimum(memory, bits);
    let most = budget(installed);
    if least > most {
        format!("Для игры желательно от {least} ГБ")
    } else if least < most {
        format!("Рекомендуем {least}–{most} ГБ")
    } else {
        format!("Рекомендуем {least} ГБ")
    }
}

struct Found<'a> {
    group: &'a FeatureGroup,
    option: &'a FeatureOption,
}

/// Only additive groups count: a switch must turn on independently of others.
fn toggle<'a>(model: &'a FeatureModel, index: usize) -> Option<Found<'a>> {
    model
        .groups
        .iter()
        .filter(|group| group.selection() != SelectionType::Single)
        .find_map(|group| {
            let option = group
                .options
                .iter()
                .find(|option| option.id == TOGGLES[index].0)?;
            Some(Found { group, option })
        })
}

pub fn has_all_toggles(model: &Option<FeatureModel>) -> bool {
    model
        .as_ref()
        .is_some_and(|model| (0..TOGGLES.len()).all(|index| toggle(model, index).is_some()))
}

/// A switch is on when every file behind it is installed, whichever group asked
/// for the file. The pilot profile lists the same mods in a preset and in extras.
pub fn read_bits(model: &Option<FeatureModel>, selection: &FeatureSelection) -> u8 {
    let Some(tree) = model else { return 0 };
    let (_, files) = features::resolve_active(model, selection);
    (0..TOGGLES.len())
        .filter(|&index| toggle(tree, index).is_some_and(|found| covered(found.option, &files)))
        .fold(0, |bits, index| bits | 1 << index)
}

fn covered(option: &FeatureOption, files: &HashSet<String>) -> bool {
    !option.files.is_empty() && option.files.iter().all(|file| files.contains(file))
}

/// Turns seven switches back into a profile selection. Groups the interface does
/// not know keep the player's earlier choice.
pub fn write_bits(
    model: &Option<FeatureModel>,
    before: &FeatureSelection,
    bits: u8,
) -> FeatureSelection {
    let mut next = before.clone();
    let Some(tree) = model else { return next };
    for group in &tree.groups {
        if group.selection() == SelectionType::Single {
            if let Some(neutral) = neutral_option(tree, group) {
                next.selected.insert(group.id.clone(), vec![neutral]);
            }
            continue;
        }
        let mine: Vec<usize> = (0..TOGGLES.len())
            .filter(|&index| toggle(tree, index).is_some_and(|found| found.group.id == group.id))
            .collect();
        if mine.is_empty() {
            continue;
        }
        let mut chosen = features::effective(group, &group.id, before);
        chosen.retain(|id| !mine.iter().any(|&index| TOGGLES[index].0 == id));
        chosen.extend(
            mine.iter()
                .filter(|&&index| bits & (1 << index) != 0)
                .map(|&index| TOGGLES[index].0.to_string()),
        );
        next.selected.insert(group.id.clone(), chosen);
    }
    next
}

/// A one-of-many group that bundles switchable files would override the switches.
/// Its leanest option, free of them, leaves the choice to the player.
fn neutral_option(tree: &FeatureModel, group: &FeatureGroup) -> Option<String> {
    let bundled = |option: &FeatureOption| {
        let files: HashSet<String> = option.files.iter().cloned().collect();
        (0..TOGGLES.len())
            .filter(|&index| toggle(tree, index).is_some_and(|found| covered(found.option, &files)))
            .count()
    };
    if group.options.iter().all(|option| bundled(option) == 0) {
        return None;
    }
    group
        .options
        .iter()
        .filter(|option| bundled(option) == 0)
        .min_by_key(|option| option.files.len())
        .map(|option| option.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: [&[&str]; 7] = [
        &["map.jar"],
        &["tweaks.jar"],
        &["anim.jar"],
        &["skins.jar"],
        &["iris.jar", "pack.zip", "sodium.jar"],
        &["far.jar"],
        &["sound.jar"],
    ];

    fn option(id: &str, files: &[&str], on: bool) -> FeatureOption {
        FeatureOption {
            id: id.into(),
            files: files.iter().map(|file| file.to_string()).collect(),
            default_enabled: on,
            ..Default::default()
        }
    }

    fn group(id: &str, kind: SelectionType, options: Vec<FeatureOption>) -> FeatureGroup {
        FeatureGroup {
            id: id.into(),
            selection: kind as i32,
            required: kind == SelectionType::Single,
            options,
            ..Default::default()
        }
    }

    fn pilot() -> Option<FeatureModel> {
        let light = ["sodium.jar", "culling.jar"];
        let normal = [&light[..], &["map.jar", "tweaks.jar", "anim.jar"]].concat();
        let pretty = [&normal[..], &["iris.jar", "pack.zip", "skins.jar"]].concat();
        let far = [&pretty[..], &["far.jar"]].concat();
        Some(FeatureModel {
            groups: vec![
                group(
                    "preset",
                    SelectionType::Single,
                    vec![
                        option("light", &light, false),
                        option("normal", &normal, true),
                        option("pretty", &pretty, false),
                        option("far", &far, false),
                    ],
                ),
                group(
                    "extra",
                    SelectionType::Multi,
                    (0..7)
                        .map(|index| option(TOGGLES[index].0, FILES[index], false))
                        .collect(),
                ),
            ],
        })
    }

    fn split() -> Option<FeatureModel> {
        let of = |ids: &[usize]| {
            ids.iter()
                .map(|&index| option(TOGGLES[index].0, FILES[index], index < 3))
                .collect()
        };
        Some(FeatureModel {
            groups: vec![
                group("comfort", SelectionType::Multi, of(&[0, 1])),
                group("graphics", SelectionType::Multi, of(&[2, 3, 4])),
                group("distance", SelectionType::Multi, of(&[5])),
                group("sound", SelectionType::Multi, of(&[6])),
            ],
        })
    }

    #[test]
    fn untouched_profiles_start_balanced() {
        for model in [pilot(), split()] {
            assert!(has_all_toggles(&model));
            assert_eq!(read_bits(&model, &FeatureSelection::default()), BALANCE);
        }
    }

    #[test]
    fn every_combination_survives_a_round_trip_and_gives_its_own_files() {
        for model in [pilot(), split()] {
            let mut sets = HashSet::new();
            for bits in 0..128u8 {
                let saved = write_bits(&model, &FeatureSelection::default(), bits);
                assert_eq!(read_bits(&model, &saved), bits);
                let mut files: Vec<_> = features::resolve_active(&model, &saved)
                    .1
                    .into_iter()
                    .collect();
                files.sort();
                sets.insert(files);
            }
            assert_eq!(sets.len(), 128);
        }
    }

    #[test]
    fn an_old_pilot_choice_is_read_from_its_files() {
        let mut far = FeatureSelection::default();
        far.selected.insert("preset".into(), vec!["far".into()]);
        assert_eq!(read_bits(&pilot(), &far), 0b11_1111);
    }

    #[test]
    fn unknown_groups_keep_the_earlier_choice() {
        let mut model = split().unwrap();
        model.groups.push(group(
            "music",
            SelectionType::Multi,
            vec![option("jazz", &["jazz.jar"], false)],
        ));
        let mut before = FeatureSelection::default();
        before.selected.insert("music".into(), vec!["jazz".into()]);
        let after = write_bits(&Some(model), &before, 0);
        assert_eq!(after.selected["music"], ["jazz"]);
    }

    #[test]
    fn a_profile_without_switches_has_none() {
        assert!(!has_all_toggles(&None));
        assert_eq!(read_bits(&None, &FeatureSelection::default()), 0);
    }

    #[test]
    fn memory_follows_the_design_table() {
        assert_eq!(
            [8, 16, 24, 4, 2].map(budget),
            [5, 12, 18, 1, 1],
            "budget by installed memory"
        );
        let memory = DEFAULT_MEMORY;
        assert_eq!(hint(&memory, BALANCE, 24), "Рекомендуем 5–18 ГБ");
        assert_eq!(hint(&memory, BALANCE, 8), "Рекомендуем 5 ГБ");
        assert_eq!(hint(&memory, 0b11_1111, 8), "Для игры желательно от 8 ГБ");
        assert_eq!(suggested(&memory, 0b11_1111, 8), 5);
        assert_eq!(suggested(&PLAIN_MEMORY, BALANCE, 24), 2);
        assert!(warning(&memory, BALANCE, 24, 24).starts_with("Системе"));
        assert!(warning(&memory, BALANCE, 24, 4).starts_with("Игре"));
        assert_eq!(warning(&memory, BALANCE, 24, 18), "");
    }
}

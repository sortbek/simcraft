pub mod class_data;
pub mod season;

use serde::{Deserialize, Serialize};

// ---- Rotation Mode ----

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RotationMode {
    #[default]
    Default,
    AssistedCombat,
    OneButton,
}

// ---- Item Origin ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemOrigin {
    Equipped,
    Bags,
    Vault,
    Loot,
}

impl ItemOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            ItemOrigin::Equipped => "equipped",
            ItemOrigin::Bags => "bags",
            ItemOrigin::Vault => "vault",
            ItemOrigin::Loot => "loot",
        }
    }
}

// ---- Raw Parsed Item (output of addon_parser, input to gear_resolver) ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawParsedItem {
    pub raw_slot: String,
    pub simc_string: String,
    pub item_id: u64,
    pub ilevel: u64,
    pub name: String,
    pub bonus_ids: Vec<u64>,
    pub enchant_id: u64,
    pub gem_id: u64,
    pub origin: ItemOrigin,
    /// True for user-edited copies injected via `# manual.{slot}=` lines;
    /// these bypass the item_id+bonus dedup and carry a content-suffixed uid.
    #[serde(default)]
    pub manual: bool,
    /// Item this was catalysed from (parsed from `redirected_base_stats=<id>`).
    #[serde(default)]
    pub source_item_id: u64,
}

// ---- Character Info ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterInfo {
    pub class_name: Option<String>,
    pub spec: Option<String>,
}

impl CharacterInfo {
    pub fn can_dual_wield(&self) -> bool {
        self.spec.as_deref().is_some_and(|spec| {
            class_data::can_dual_wield(self.class_name.as_deref().unwrap_or(""), spec)
        })
    }

    pub fn max_armor(&self) -> Option<u64> {
        self.class_name
            .as_deref()
            .and_then(class_data::class_max_armor)
    }
}

// ---- Talent Loadout ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TalentLoadout {
    pub name: String,
    pub talent_string: String,
    pub is_active: bool,
}

// ---- Parse Result (output of addon_parser) ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParseResult {
    pub items: Vec<RawParsedItem>,
    pub character: CharacterInfo,
    pub base_profile: String,
    pub talent_loadouts: Vec<TalentLoadout>,
}

// ---- Bonus Resolution Result ----

#[derive(Debug, Clone, Default)]
pub struct BonusResolved {
    pub quality: Option<u64>,
    pub ilevel: Option<u64>,
    pub tag: Option<String>,
    pub sockets: Option<u64>,
    pub upgrade: Option<String>,
    pub season_id: Option<u64>,
}

// ---- Item Info (output of item_db::get_item_info) ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemInfo {
    pub item_id: u64,
    pub name: String,
    pub icon: String,
    pub ilevel: u64,
    pub quality: u64,
    pub quality_name: String,
    pub tag: String,
    pub upgrade: String,
    pub sockets: u64,
    pub armor_subclass: u64,
    pub inventory_type: u64,
    pub item_class: u64,
    pub item_subclass: u64,
}

impl ItemInfo {
    /// Fallback for items not found in the DB.
    pub fn unknown(item_id: u64) -> Self {
        Self {
            item_id,
            name: format!("Item {}", item_id),
            icon: "inv_misc_questionmark".to_string(),
            ilevel: 0,
            quality: 1,
            quality_name: "common".to_string(),
            tag: String::new(),
            upgrade: String::new(),
            sockets: 0,
            armor_subclass: 0,
            inventory_type: 0,
            item_class: 0,
            item_subclass: 0,
        }
    }
}

// ---- Resolved Item (output of gear_resolver) ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedItem {
    /// Stable identity: "item_id:sorted_bonus_ids:origin:raw_slot"
    pub uid: String,
    pub slot: String,
    pub item_id: u64,
    pub ilevel: u64,
    pub simc_string: String,
    pub origin: ItemOrigin,
    pub bonus_ids: Vec<u64>,
    pub enchant_id: u64,
    pub gem_id: u64,
    /// All gem item ids from `gem_id=A/B/...` (empty when unsocketed).
    #[serde(default)]
    pub gem_ids: Vec<u64>,
    /// User-edited copy; its gem/enchant state is an explicit choice.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub is_manual: bool,
    /// Display info from item DB.
    pub name: String,
    pub icon: String,
    pub quality: u64,
    pub quality_color: String,
    pub tag: String,
    pub upgrade: String,
    pub sockets: u64,
    /// Enchant display name (empty if none).
    pub enchant_name: String,
    /// Item ID of the enchant scroll (for localized name lookup).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub enchant_item_id: u64,
    /// Gem display name (empty if none).
    pub gem_name: String,
    /// Gem icon (empty if none).
    pub gem_icon: String,
    /// Season ID from upgrade track (0 if none).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub season_id: u64,
    /// Whether this item is a catalyst-generated tier alternative.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_catalyst: bool,
    /// Item this was catalysed from; its secondaries carry over.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub source_item_id: u64,
    /// Whether this item can be converted via Revival Catalyst.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_catalyst: bool,
    /// Whether this item is a Void Forge-generated alternative.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub is_void_forge: bool,
    /// Whether this item can be converted via Void Forge.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub can_void_forge: bool,
    /// Whether the game data leaves the sim nothing to value, so it sims at zero.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub no_sim_value: bool,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

// ---- Slot Resolution ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotResolution {
    pub equipped: Option<ResolvedItem>,
    pub alternatives: Vec<ResolvedItem>,
}

// ---- Full Gear Resolve Result ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveGearResponse {
    pub character: CharacterResolveInfo,
    pub base_profile: String,
    pub slots: std::collections::HashMap<String, SlotResolution>,
    pub excluded: Vec<ExcludedItem>,
    pub talent_loadouts: Vec<TalentLoadout>,
    /// Number of catalyst charges available (None if not detected in addon export).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalyst_charges: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterResolveInfo {
    pub class_name: Option<String>,
    pub spec: Option<String>,
    pub can_dual_wield: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExcludedItem {
    pub uid: String,
    pub item_id: u64,
    pub name: String,
    pub reason: String,
}

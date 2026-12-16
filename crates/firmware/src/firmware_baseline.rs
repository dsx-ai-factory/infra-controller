/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Parses SOT firmware manifests: one product, one milestone, and the firmware
//! each board type should run.
//!
//! RMS installs firmware from the stored manifest, so parsing accepts only what
//! RMS's manifest parser (nv-rms `domain::firmware_manifest`) accepts, and reads
//! channels, board types and NVOS the way its update planner
//! (`firmware_object_handlers::plan`) does. RMS still validates download
//! locations and file names when it downloads them.
//!
//! Numbers are decoded only inside `LinkxRollout`, which RMS reads as a JSON
//! value, so nothing else about acceptance, and nothing about the hash, depends
//! on `serde_json` features.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use model::rack_type::RackCapabilityType;
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

/// How many arrays and objects deep `BoardSKUs` may nest, counting itself.
/// Hashing recurses once per level, and parsing does not limit nesting in the
/// fields it skips, so this keeps a hostile manifest from overflowing the stack.
const MAX_BOARD_SKUS_DEPTH: usize = 128;

/// A parsed SOT manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareBaseline {
    /// `ProductName`, trimmed.
    pub product: String,
    /// The milestone's `Name`, trimmed.
    pub milestone: String,
    /// Hex SHA-256 that identifies the firmware content, so a re-export with
    /// the same firmware gets the same value. It covers `ProductName`, the
    /// milestone `Name` and everything in `BoardSKUs`, including unsupported
    /// boards and `Locations`, but not other milestone fields such as `Tests`
    /// and `Tags`. Key order, whitespace and string escapes do not count;
    /// numbers count as written, so `1.50` and `1.5` differ.
    pub content_sha256: String,
    /// Boards with a supported `Type` and at least one versioned component
    /// (or versioned NVOS on a switch tray), in document order.
    pub boards: Vec<BoardSku>,
    /// The NVOS target for every switch tray, by channel. RMS installs the one
    /// switch tray `Software.NVOS` entry with the requested channel on every
    /// switch, whichever board lists it. Entries on switch boards skipped as
    /// unversioned are left out of this map, though they still count for
    /// [`ManifestError::DuplicateNvos`].
    pub nvos: BTreeMap<Channel, Nvos>,
    /// Warnings in board order. Within a board: entry warnings in list order,
    /// Firmware before Software, then sorted version conflicts, then
    /// components shared with earlier boards, then skipping a board without
    /// versioned components.
    pub warnings: Vec<ManifestWarning>,
}

/// A board from `BoardSKUs` with a supported `Type` and at least one versioned
/// component (or versioned NVOS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardSku {
    /// The device type the board's `Type` maps to.
    pub device_type: RackCapabilityType,
    /// The board's `Name`, trimmed.
    pub name: Option<String>,
    /// Part numbers from the comma-separated `SKUID`, trimmed, without blanks.
    pub part_numbers: Vec<String>,
    /// Entries from `Components.Firmware`, then `Components.Software`, except
    /// NVOS, which is in [`FirmwareBaseline::nvos`].
    pub components: Vec<Component>,
}

/// A firmware package or software entry on a board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    /// The `Components` list the entry came from.
    pub section: Section,
    /// The entry's `Component`, as written, because RMS matches names exactly
    /// apart from `-` versus space.
    pub name: String,
    /// The entry's `Version`, trimmed.
    pub version: Option<String>,
    /// The signing channel from the entry's `Type`.
    pub channel: Channel,
    /// The entry's `SKUID`, trimmed, which tells variants of one component apart.
    pub sku_id: Option<String>,
    /// The entry's `SubComponents`.
    pub subcomponents: Vec<SubComponent>,
}

/// The NVOS entry that supplies a channel's switch grading target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nvos {
    /// The entry's `Version`, trimmed.
    pub version: Option<String>,
    /// The entry's `SKUID`, trimmed.
    pub sku_id: Option<String>,
    /// The entry's `SubComponents`.
    pub subcomponents: Vec<SubComponent>,
}

/// A chip inside a component, such as a GPU inside an HMC package. Devices
/// report versions per chip, so grading compares mostly these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubComponent {
    /// The subcomponent's `Component`, as written.
    pub name: String,
    /// The subcomponent's `Version`, trimmed.
    pub version: Option<String>,
    /// The subcomponent's `SKUID`, trimmed, which tells chip variants apart.
    pub sku_id: Option<String>,
}

/// The `Components` list an entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Section {
    /// `Components.Firmware`.
    Firmware,
    /// `Components.Software`, such as NVOS and host software.
    Software,
}

/// The signing channel from an entry's `Type`, read the way RMS reads it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Channel {
    /// Production-signed: `Type` is `prod` in any letter case, ignoring
    /// surrounding spaces. A VR-NVL72 `BMC`, `HMC` or `BMC+CPLD+SMA+ERoT+SBIOS`
    /// entry is Prod without a `Type` too, because RMS infers it.
    Prod,
    /// Debug-signed: `Type` is `dev` in any letter case, ignoring surrounding
    /// spaces.
    Dev,
    /// No `Type`, on a Software entry. RMS never selects it.
    Unspecified,
    /// Any other `Type`, trimmed, with ASCII letters lowercased. Neither Prod
    /// nor Dev racks select it.
    Other(String),
}

/// Why a manifest cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    /// RMS's manifest parser would reject the document, for example because
    /// it is not JSON or a field is missing, mistyped, repeated or blank. Holds
    /// the parser's message, after the field's path unless the whole document
    /// is at fault.
    #[error("invalid SOT: {0}")]
    Invalid(String),
    /// `Milestones` does not hold exactly one milestone. Holds the count found.
    #[error("SOT must have exactly one milestone, found {0}")]
    MilestoneCount(usize),
    /// `ProductName` or the milestone `Name` contains `/` or `\`. RMS builds a
    /// firmware object ID from them that must be one path component.
    #[error("SOT {0} must not contain a slash or backslash")]
    UnsafeName(&'static str),
    /// `BoardSKUs` nests arrays and objects more than 128 levels deep, counting
    /// itself, which is too deep to hash.
    #[error("SOT BoardSKUs nests more than {} levels", MAX_BOARD_SKUS_DEPTH)]
    BoardSkusTooDeep,
    /// A Firmware entry on a supported board has no `Type`. RMS refuses an
    /// update that would flash such an entry; NICo rejects all of them,
    /// because it cannot tell which ones RMS flashes.
    // xtask:allow-error-case: Type is an SOT field
    #[error("SOT {location} ({component}) has no Type, which RMS requires to flash it")]
    MissingChannel {
        /// Where the entry is, such as
        /// `Milestones[0].BoardSKUs[0].Components.Firmware[0]`.
        location: String,
        /// The entry's `Component`.
        component: String,
    },
    /// Two switch tray NVOS entries have the same channel. RMS installs NVOS
    /// only when exactly one entry matches.
    #[error("SOT {first} and {second} are both NVOS for {channel}, but RMS needs exactly one")]
    DuplicateNvos {
        /// The channel both entries have.
        channel: Channel,
        /// Where the first entry is.
        first: String,
        /// Where the second entry is.
        second: String,
    },
    /// No board has a supported `Type`.
    // xtask:allow-error-case: Type is an SOT field
    #[error("SOT has no board with a supported Type")]
    NoKnownBoards,
    /// No component or subcomponent on a supported board has a version.
    #[error("SOT has no component with a version")]
    NoVersionedComponents,
}

/// A problem that does not stop the manifest from being used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestWarning {
    /// The board's `Name`, or its `BoardSKUs[index]` position.
    pub board: String,
    /// What is wrong on that board.
    pub kind: ManifestWarningKind,
}

/// What a [`ManifestWarning`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestWarningKind {
    /// The board's `Type` is not a supported device type. It is skipped.
    UnknownBoardType {
        /// The board's `Type`, trimmed.
        board_type: String,
    },
    /// No component or subcomponent on the board (including NVOS on a switch
    /// tray) has a version. It is skipped.
    UnversionedBoard,
    /// A Software entry named NVOS on a board that is not a switch tray. RMS
    /// does not install it, so it is skipped.
    IgnoredNvos {
        /// The entry's position on the board, such as `Software[0] (NVOS)`.
        location: String,
    },
    /// An entry without a `Type` that does not stop the manifest: a VR-NVL72
    /// package RMS treats as Prod, a Software entry, which gets
    /// [`Channel::Unspecified`], or NVOS, which is skipped because RMS
    /// installs only NVOS with a `Type`.
    MissingChannel {
        /// The entry's name.
        component: String,
        /// [`Channel::Prod`] where RMS infers it, otherwise
        /// [`Channel::Unspecified`].
        channel: Channel,
    },
    /// An entry whose `Type` is not `Prod` or `Dev`. It becomes
    /// [`Channel::Other`].
    UnknownChannel {
        /// The entry's name.
        component: String,
        /// The entry's `Type`, as written.
        channel: String,
    },
    /// A Firmware component with the same name and channel as one on an
    /// earlier board that RMS reads for the same device type. RMS refuses an
    /// update that would flash a component it finds on two boards; this is a
    /// warning because NICo cannot tell which components RMS flashes. Names
    /// that differ only in `-` versus space count as the same, as in RMS.
    SharedComponent {
        /// The component's name on this board.
        component: String,
        /// The channel both entries have.
        channel: Channel,
        /// The earlier board.
        other_board: String,
    },
    /// One component, or one subcomponent across those entries, listed with
    /// different versions for the same section, channel and SKU ID, so
    /// grading cannot tell which version is desired.
    ConflictingVersions {
        /// The list containing the conflicting entries.
        section: Section,
        /// The signing channel of the conflicting entries.
        channel: Channel,
        /// The component's name as written in the manifest.
        component: String,
        /// The component's `SKUID`, when supplied.
        component_sku_id: Option<String>,
        /// The chip's name for a conflict within a component.
        subcomponent: Option<String>,
        /// The subcomponent's `SKUID` for a conflict within a component.
        subcomponent_sku_id: Option<String>,
        /// The distinct versions, sorted.
        versions: Vec<String>,
    },
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prod => f.write_str("Prod"),
            Self::Dev => f.write_str("Dev"),
            Self::Unspecified => f.write_str("no Type"),
            Self::Other(channel) => write!(f, "Type {channel:?}"),
        }
    }
}

impl fmt::Display for ManifestWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.board, self.kind)
    }
}

impl fmt::Display for ManifestWarningKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownBoardType { board_type } => {
                write!(f, "skipped the board: unsupported Type {board_type:?}")
            }
            Self::UnversionedBoard => f.write_str("skipped the board: no component has a version"),
            Self::IgnoredNvos { location } => write!(
                f,
                "skipped {location}: RMS installs NVOS only from a switch tray"
            ),
            Self::MissingChannel {
                component,
                channel: Channel::Prod,
            } => write!(f, "{component} has no Type and is treated as Prod"),
            Self::MissingChannel { component, .. } => write!(
                f,
                "{component} has no Type, so neither Prod nor Dev racks use it"
            ),
            Self::UnknownChannel { component, channel } => write!(
                f,
                "{component} has Type {channel:?}, which neither Prod nor Dev racks use"
            ),
            Self::SharedComponent {
                component,
                channel,
                other_board,
            } => write!(
                f,
                "Firmware {component:?} ({channel}) is also on {other_board}; RMS refuses to flash a component listed on two boards"
            ),
            Self::ConflictingVersions {
                section,
                channel,
                component,
                component_sku_id,
                subcomponent,
                subcomponent_sku_id,
                versions,
            } => {
                write!(f, "{} {component:?}", section.key())?;
                if let Some(chip) = subcomponent {
                    write!(f, "/{chip:?}")?;
                }
                write!(f, " ({channel}")?;
                if let Some(sku) = component_sku_id {
                    write!(f, ", component SKUID {sku}")?;
                }
                if let Some(sku) = subcomponent_sku_id {
                    write!(f, ", subcomponent SKUID {sku}")?;
                }
                write!(
                    f,
                    ") is listed with different versions: {}",
                    versions.join(", ")
                )
            }
        }
    }
}

impl FirmwareBaseline {
    /// Parses an SOT manifest. Fails for a manifest RMS would reject or NICo
    /// cannot grade, and reports problems that do not stop it from being used
    /// as [`FirmwareBaseline::warnings`].
    pub fn parse(json: &str) -> Result<Self, ManifestError> {
        let manifest = schema::parse(json).map_err(ManifestError::Invalid)?;

        let [milestone] = manifest.milestones.as_slice() else {
            return Err(ManifestError::MilestoneCount(manifest.milestones.len()));
        };
        for (field, value) in [
            ("ProductName", &manifest.product_name),
            ("milestone Name", &milestone.name),
        ] {
            if value.contains(['/', '\\']) {
                return Err(ManifestError::UnsafeName(field));
            }
        }

        let mut parser = Parser {
            vr_nvl72: manifest.product_name.eq_ignore_ascii_case("VR-NVL72"),
            seen_known_board: false,
            nvos: BTreeMap::new(),
            flashed: BTreeMap::new(),
            warnings: Vec::new(),
        };
        let mut boards = Vec::new();
        for (index, board) in milestone.board_skus.iter().enumerate() {
            boards.extend(parser.board(index, board)?);
        }
        if !parser.seen_known_board {
            return Err(ManifestError::NoKnownBoards);
        }
        if boards.is_empty() {
            return Err(ManifestError::NoVersionedComponents);
        }

        Ok(Self {
            product: manifest.product_name.trim().to_owned(),
            milestone: milestone.name.trim().to_owned(),
            content_sha256: content_sha256(json)?,
            boards,
            nvos: parser
                .nvos
                .into_iter()
                .filter_map(|(channel, (_, nvos))| nvos.map(|nvos| (channel, nvos)))
                .collect(),
            warnings: parser.warnings,
        })
    }
}

impl Component {
    fn listing(&self) -> Listing<'_> {
        let key = (
            self.section,
            self.name.as_str(),
            &self.channel,
            self.sku_id.as_deref(),
        );
        (key, self.version.as_deref(), &self.subcomponents)
    }
}

impl Nvos {
    fn listing<'a>(&'a self, channel: &'a Channel) -> Listing<'a> {
        let key = (Section::Software, "NVOS", channel, self.sku_id.as_deref());
        (key, self.version.as_deref(), &self.subcomponents)
    }
}

impl Section {
    fn key(self) -> &'static str {
        match self {
            Self::Firmware => "Firmware",
            Self::Software => "Software",
        }
    }
}

/// A copy of RMS's manifest schema (nv-rms `domain::firmware_manifest`), so
/// NICo rejects what RMS's parser rejects. Fields NICo does not use are still
/// declared, so their types and duplicates are checked as RMS checks them.
/// Every record must be a JSON object: serde would also read these structs
/// from arrays by field position, and NICo's fields are not in RMS's order.
mod schema {
    use std::fmt;
    use std::marker::PhantomData;

    use serde::de::{self, MapAccess, Visitor};
    use serde::{Deserialize, Deserializer};

    /// Parses a manifest. Returns the parser's message, after the field's path
    /// unless the whole document is at fault.
    pub(super) fn parse(json: &str) -> Result<Manifest, String> {
        let mut deserializer = serde_json::Deserializer::from_str(json);
        let Object(manifest) = serde_path_to_error::deserialize(&mut deserializer)
            .map_err(|error| error.to_string())?;
        deserializer.end().map_err(|error| error.to_string())?;
        Ok(manifest)
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    pub(super) struct Manifest {
        #[serde(deserialize_with = "nonempty")]
        pub(super) product_name: String,
        #[serde(deserialize_with = "objects")]
        pub(super) milestones: Vec<Milestone>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    pub(super) struct Milestone {
        #[serde(deserialize_with = "nonempty")]
        pub(super) name: String,
        #[serde(rename = "State")]
        _state: Option<String>,
        #[serde(rename = "BoardSKUs", deserialize_with = "objects")]
        pub(super) board_skus: Vec<Board>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    pub(super) struct Board {
        #[serde(rename = "SKUID")]
        pub(super) sku_id: Option<String>,
        #[serde(default)]
        pub(super) name: String,
        #[serde(rename = "Type", deserialize_with = "nonempty")]
        pub(super) board_type: String,
        #[serde(deserialize_with = "object")]
        pub(super) components: Components,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    pub(super) struct Components {
        #[serde(default, deserialize_with = "objects")]
        pub(super) software: Vec<Component>,
        #[serde(default, deserialize_with = "objects")]
        pub(super) firmware: Vec<Component>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    pub(super) struct Component {
        #[serde(rename = "LinkxRollout")]
        _linkx_rollout: Option<serde_json::Value>,
        #[serde(deserialize_with = "nonempty")]
        pub(super) component: String,
        pub(super) version: Option<String>,
        #[serde(rename = "Type")]
        pub(super) channel: Option<String>,
        #[serde(rename = "Bundle")]
        _bundle: Option<String>,
        #[serde(rename = "FileNames", default)]
        _file_names: Vec<String>,
        #[serde(rename = "Locations", default, deserialize_with = "objects")]
        _locations: Vec<Location>,
        #[serde(default, deserialize_with = "objects")]
        pub(super) sub_components: Vec<SubComponent>,
        /// Not in RMS's schema, so RMS ignores it; NICo needs it as a string.
        #[serde(rename = "SKUID")]
        pub(super) sku_id: Option<String>,
    }

    #[derive(Deserialize)]
    struct Location {
        #[serde(rename = "Location")]
        _location: Option<String>,
        #[serde(rename = "LocationType")]
        _location_type: Option<String>,
        #[serde(rename = "PackageName")]
        _package_name: Option<String>,
        #[serde(rename = "Type")]
        _artifact_type: Option<String>,
        #[serde(rename = "FileName")]
        _file_name: Option<String>,
        #[serde(rename = "Sha256", default, deserialize_with = "sha256")]
        _sha256: (),
        #[serde(rename = "Required")]
        _required: Option<bool>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    pub(super) struct SubComponent {
        #[serde(deserialize_with = "nonempty")]
        pub(super) component: String,
        pub(super) version: String,
        #[serde(rename = "SKUID")]
        pub(super) sku_id: Option<String>,
        #[serde(rename = "Type")]
        _component_type: Option<String>,
    }

    /// A record read only from a JSON object.
    struct Object<T>(T);

    impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct ObjectVisitor<T>(PhantomData<T>);

            impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
                type Value = Object<T>;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("a JSON object")
                }

                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                    T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
                }
            }

            deserializer.deserialize_map(ObjectVisitor(PhantomData))
        }
    }

    fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        let Object(value) = Object::deserialize(deserializer)?;
        Ok(value)
    }

    fn objects<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Vec<T>, D::Error> {
        let objects: Vec<Object<T>> = Vec::deserialize(deserializer)?;
        Ok(objects.into_iter().map(|Object(value)| value).collect())
    }

    fn nonempty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.trim().is_empty() {
            return Err(de::Error::custom("expected a nonempty string"));
        }
        Ok(value)
    }

    fn sha256<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
        match Option::<String>::deserialize(deserializer)? {
            Some(digest)
                if digest.trim().len() != 64
                    || !digest.trim().bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                Err(de::Error::custom(
                    "invalid Sha256: expected 64 hex characters",
                ))
            }
            _ => Ok(()),
        }
    }
}

/// An object's members, with values left undecoded. A repeated key, possible
/// only in fields the typed parse skips, keeps its last value.
type Members<'a> = BTreeMap<String, &'a RawValue>;

/// Entries grading treats as one target: same section, name, channel and SKU
/// ID.
type EntryKey<'a> = (Section, &'a str, &'a Channel, Option<&'a str>);

/// An entry's key, version and subcomponents, for conflict checks.
type Listing<'a> = (EntryKey<'a>, Option<&'a str>, &'a [SubComponent]);

/// State shared across boards while parsing.
struct Parser {
    vr_nvl72: bool,
    /// Whether any board had a supported `Type`, even if skipped as a stub.
    seen_known_board: bool,
    /// Each channel's NVOS target, with its entry's location for
    /// [`ManifestError::DuplicateNvos`]. The `Option` is cleared when the
    /// owning board is skipped as unversioned, so the duplicate check still
    /// matches RMS without leaving an unversioned entry in the baseline.
    nvos: BTreeMap<Channel, (String, Option<Nvos>)>,
    /// The first board with each Prod or Dev Firmware component, by RMS
    /// lookup key, name with `-` read as a space, and channel.
    flashed: BTreeMap<(&'static str, String, Channel), (usize, String)>,
    warnings: Vec<ManifestWarning>,
}

impl Parser {
    fn warn(&mut self, board: &str, kind: ManifestWarningKind) {
        self.warnings.push(ManifestWarning {
            board: board.to_owned(),
            kind,
        });
    }

    /// Reads `BoardSKUs[index]`. Returns `None`, with a warning, for a board
    /// without a supported `Type` or without any versioned component.
    fn board(
        &mut self,
        index: usize,
        board: &schema::Board,
    ) -> Result<Option<BoardSku>, ManifestError> {
        let name = nonblank(Some(board.name.as_str()));
        let label = name
            .clone()
            .unwrap_or_else(|| format!("BoardSKUs[{index}]"));
        let board_type = board.board_type.trim();
        let Some(device_type) = device_type_for_board(board_type) else {
            let board_type = board_type.to_owned();
            self.warn(&label, ManifestWarningKind::UnknownBoardType { board_type });
            return Ok(None);
        };
        self.seen_known_board = true;

        let path = format!("Milestones[0].BoardSKUs[{index}].Components");
        let on_switch = device_type == RackCapabilityType::Switch;
        let mut components = Vec::new();
        let mut selected_nvos = Vec::new();
        for (section, entries) in [
            (Section::Firmware, &board.components.firmware),
            (Section::Software, &board.components.software),
        ] {
            for (position, entry) in entries.iter().enumerate() {
                let location = format!("{path}.{}[{position}]", section.key());
                if section == Section::Software && entry.component.eq_ignore_ascii_case("NVOS") {
                    let selected = self.nvos(&label, on_switch, position, location, entry)?;
                    selected_nvos.extend(selected);
                } else {
                    components.push(self.component(&label, section, location, entry)?);
                }
            }
        }

        let listings = components.iter().map(Component::listing).chain(
            selected_nvos
                .iter()
                .map(|(channel, nvos)| nvos.listing(channel)),
        );
        warn_conflicting_versions(&label, listings, &mut self.warnings);
        self.warn_shared_components(index, &label, &device_type, &components);

        let has_versioned_component = components
            .iter()
            .any(|component| has_version(component.version.as_deref(), &component.subcomponents))
            || selected_nvos
                .iter()
                .any(|(_, nvos)| has_version(nvos.version.as_deref(), &nvos.subcomponents));
        if !has_versioned_component {
            for (channel, _) in selected_nvos {
                if let Some((_, nvos)) = self.nvos.get_mut(&channel) {
                    *nvos = None;
                }
            }
            self.warn(&label, ManifestWarningKind::UnversionedBoard);
            return Ok(None);
        }

        Ok(Some(BoardSku {
            device_type,
            name,
            part_numbers: board
                .sku_id
                .iter()
                .flat_map(|sku_id| sku_id.split(','))
                .filter_map(|part_number| nonblank(Some(part_number)))
                .collect(),
            components,
        }))
    }

    /// Reads a Firmware entry, or a Software entry other than NVOS.
    fn component(
        &mut self,
        board: &str,
        section: Section,
        location: String,
        entry: &schema::Component,
    ) -> Result<Component, ManifestError> {
        let name = &entry.component;
        let channel = match self.channel(board, name, entry.channel.as_deref()) {
            Some(channel) => channel,
            None if self.vr_nvl72 && is_vr_nvl72_package(name) => {
                let component = name.clone();
                let channel = Channel::Prod;
                self.warn(
                    board,
                    ManifestWarningKind::MissingChannel { component, channel },
                );
                Channel::Prod
            }
            None if section == Section::Firmware => {
                let component = name.clone();
                return Err(ManifestError::MissingChannel {
                    location,
                    component,
                });
            }
            None => {
                let component = name.clone();
                let channel = Channel::Unspecified;
                self.warn(
                    board,
                    ManifestWarningKind::MissingChannel { component, channel },
                );
                Channel::Unspecified
            }
        };
        Ok(Component {
            section,
            name: name.clone(),
            version: nonblank(entry.version.as_deref()),
            channel,
            sku_id: nonblank(entry.sku_id.as_deref()),
            subcomponents: subcomponents(&entry.sub_components),
        })
    }

    /// Reads a Software entry named NVOS. Returns the grading target it
    /// supplies, or `None`, with a warning, for NVOS RMS does not install.
    fn nvos(
        &mut self,
        board: &str,
        on_switch: bool,
        position: usize,
        location: String,
        entry: &schema::Component,
    ) -> Result<Option<(Channel, Nvos)>, ManifestError> {
        if !on_switch {
            let location = format!("Software[{position}] ({})", entry.component);
            self.warn(board, ManifestWarningKind::IgnoredNvos { location });
            return Ok(None);
        }
        let Some(channel) = self.channel(board, &entry.component, entry.channel.as_deref()) else {
            let component = entry.component.clone();
            let channel = Channel::Unspecified;
            self.warn(
                board,
                ManifestWarningKind::MissingChannel { component, channel },
            );
            return Ok(None);
        };
        if let Some((first, _)) = self.nvos.get(&channel) {
            return Err(ManifestError::DuplicateNvos {
                channel,
                first: first.clone(),
                second: location,
            });
        }
        let nvos = Nvos {
            version: nonblank(entry.version.as_deref()),
            sku_id: nonblank(entry.sku_id.as_deref()),
            subcomponents: subcomponents(&entry.sub_components),
        };
        self.nvos
            .insert(channel.clone(), (location, Some(nvos.clone())));
        Ok(Some((channel, nvos)))
    }

    /// Reads an entry's `Type`, warning about one that is not Prod or Dev.
    /// Returns `None` for a missing or blank one.
    fn channel(&mut self, board: &str, component: &str, value: Option<&str>) -> Option<Channel> {
        let value = value.filter(|value| !value.trim().is_empty())?;
        let trimmed = value.trim();
        Some(if trimmed.eq_ignore_ascii_case("prod") {
            Channel::Prod
        } else if trimmed.eq_ignore_ascii_case("dev") {
            Channel::Dev
        } else {
            let kind = ManifestWarningKind::UnknownChannel {
                component: component.to_owned(),
                channel: value.to_owned(),
            };
            self.warn(board, kind);
            Channel::Other(trimmed.to_ascii_lowercase())
        })
    }

    /// Warns about Prod and Dev Firmware components that an earlier board
    /// read for the same device type also lists.
    fn warn_shared_components(
        &mut self,
        index: usize,
        board: &str,
        device_type: &RackCapabilityType,
        components: &[Component],
    ) {
        let lookup_keys: &[&'static str] = match device_type {
            RackCapabilityType::Compute => &["Compute Node", "Power Shelf"],
            RackCapabilityType::Switch => &["Switch Tray"],
            RackCapabilityType::PowerShelf => &["Power Shelf"],
        };
        let mut shared = BTreeSet::new();
        for component in components.iter().filter(|component| {
            component.section == Section::Firmware
                && matches!(component.channel, Channel::Prod | Channel::Dev)
        }) {
            let name = component.name.replace('-', " ");
            for &lookup_key in lookup_keys {
                let key = (lookup_key, name.clone(), component.channel.clone());
                match self.flashed.entry(key) {
                    Entry::Vacant(first) => {
                        first.insert((index, board.to_owned()));
                    }
                    Entry::Occupied(first) if first.get().0 != index => {
                        shared.insert((
                            first.get().1.clone(),
                            component.name.clone(),
                            component.channel.clone(),
                        ));
                    }
                    Entry::Occupied(_) => {}
                }
            }
        }
        for (other_board, component, channel) in shared {
            let kind = ManifestWarningKind::SharedComponent {
                component,
                channel,
                other_board,
            };
            self.warn(board, kind);
        }
    }
}

/// Maps a trimmed board `Type` to a device type. Accepts the spellings RMS
/// accepts, in any letter case: `Compute Node`, `Compute Tray`, `Switch Tray`,
/// `Power Shelf` and `PowerShelf`.
fn device_type_for_board(board_type: &str) -> Option<RackCapabilityType> {
    let is = |spelling: &str| board_type.eq_ignore_ascii_case(spelling);
    if is("Compute Node") || is("Compute Tray") {
        Some(RackCapabilityType::Compute)
    } else if is("Switch Tray") {
        Some(RackCapabilityType::Switch)
    } else if is("Power Shelf") || is("PowerShelf") {
        Some(RackCapabilityType::PowerShelf)
    } else {
        None
    }
}

/// Whether RMS infers Prod for a VR-NVL72 entry without a `Type`. RMS matches
/// these names exactly, letter case included.
fn is_vr_nvl72_package(component: &str) -> bool {
    matches!(component, "HMC" | "BMC" | "BMC+CPLD+SMA+ERoT+SBIOS")
}

fn subcomponents(entries: &[schema::SubComponent]) -> Vec<SubComponent> {
    entries
        .iter()
        .map(|entry| SubComponent {
            name: entry.component.clone(),
            version: nonblank(Some(entry.version.as_str())),
            sku_id: nonblank(entry.sku_id.as_deref()),
        })
        .collect()
}

fn has_version(version: Option<&str>, subcomponents: &[SubComponent]) -> bool {
    version.is_some()
        || subcomponents
            .iter()
            .any(|subcomponent| subcomponent.version.is_some())
}

/// Trims a string; a missing or blank one reads as `None`.
fn nonblank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Warns when entries with the same key list different versions, and when
/// subcomponents with the same name and SKU ID across those entries do.
fn warn_conflicting_versions<'a>(
    board: &str,
    listings: impl IntoIterator<Item = Listing<'a>>,
    warnings: &mut Vec<ManifestWarning>,
) {
    type Versions<'a> = BTreeSet<&'a str>;
    type SubcomponentKey<'a> = (&'a str, Option<&'a str>);
    let mut entries: BTreeMap<
        EntryKey<'a>,
        (Versions<'a>, BTreeMap<SubcomponentKey<'a>, Versions<'a>>),
    > = BTreeMap::new();
    for (key, version, subcomponents) in listings {
        let (versions, by_subcomponent) = entries.entry(key).or_default();
        versions.extend(version);
        for subcomponent in subcomponents {
            if let Some(version) = subcomponent.version.as_deref() {
                by_subcomponent
                    .entry((subcomponent.name.as_str(), subcomponent.sku_id.as_deref()))
                    .or_default()
                    .insert(version);
            }
        }
    }

    for (key, (versions, by_subcomponent)) in entries {
        push_conflict(warnings, board, key, None, &versions);
        for (subcomponent, versions) in by_subcomponent {
            push_conflict(warnings, board, key, Some(subcomponent), &versions);
        }
    }
}

fn push_conflict(
    warnings: &mut Vec<ManifestWarning>,
    board: &str,
    (section, name, channel, component_sku_id): EntryKey<'_>,
    subcomponent: Option<(&str, Option<&str>)>,
    versions: &BTreeSet<&str>,
) {
    if versions.len() > 1 {
        warnings.push(ManifestWarning {
            board: board.to_owned(),
            kind: ManifestWarningKind::ConflictingVersions {
                section,
                channel: channel.clone(),
                component: name.to_owned(),
                component_sku_id: component_sku_id.map(str::to_owned),
                subcomponent: subcomponent.map(|(name, _)| name.to_owned()),
                subcomponent_sku_id: subcomponent.and_then(|(_, sku)| sku).map(str::to_owned),
                versions: versions.iter().map(|v| (*v).to_owned()).collect(),
            },
        });
    }
}

/// The fields [`FirmwareBaseline::content_sha256`] covers, left undecoded.
#[derive(Deserialize)]
struct HashedFields<'a> {
    #[serde(rename = "ProductName", borrow)]
    product: &'a RawValue,
    #[serde(rename = "Milestones", borrow)]
    milestones: Vec<HashedMilestone<'a>>,
}

#[derive(Deserialize)]
struct HashedMilestone<'a> {
    #[serde(rename = "Name", borrow)]
    name: &'a RawValue,
    #[serde(rename = "BoardSKUs", borrow)]
    board_skus: &'a RawValue,
}

/// Computes [`FirmwareBaseline::content_sha256`] for a manifest that already
/// parsed.
fn content_sha256(json: &str) -> Result<String, ManifestError> {
    let fields: HashedFields<'_> =
        serde_json::from_str(json).map_err(|error| ManifestError::Invalid(error.to_string()))?;
    let [milestone] = fields.milestones.as_slice() else {
        return Err(ManifestError::MilestoneCount(fields.milestones.len()));
    };
    let mut canonical = String::from("[");
    let parts = [
        ("ProductName", fields.product),
        ("Milestones[0].Name", milestone.name),
        ("Milestones[0].BoardSKUs", milestone.board_skus),
    ];
    for (index, (location, part)) in parts.into_iter().enumerate() {
        if index > 0 {
            canonical.push(',');
        }
        write_canonical(part, 0, &mut location.to_owned(), &mut canonical)?;
    }
    canonical.push(']');
    Ok(hex::encode(Sha256::digest(canonical)))
}

/// Writes a JSON value with object keys sorted, no whitespace between tokens
/// and strings escaped the way `serde_json` escapes them. Numbers and literals
/// are copied as written. `depth` counts the arrays and objects around it;
/// `location` is its path, for errors in fields the typed parse skipped.
fn write_canonical(
    value: &RawValue,
    depth: usize,
    location: &mut String,
    out: &mut String,
) -> Result<(), ManifestError> {
    let parent_len = location.len();
    let text = value.get();
    match text.as_bytes().first() {
        Some(b'{' | b'[') if depth == MAX_BOARD_SKUS_DEPTH => {
            return Err(ManifestError::BoardSkusTooDeep);
        }
        Some(b'{') => {
            out.push('{');
            let members: Members<'_> = decode(text, location)?;
            for (index, (key, member)) in members.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                location.push('.');
                location.push_str(&key);
                write_string(key, out);
                out.push(':');
                write_canonical(member, depth + 1, location, out)?;
                location.truncate(parent_len);
            }
            out.push('}');
        }
        Some(b'[') => {
            out.push('[');
            let items: Vec<&RawValue> = decode(text, location)?;
            for (index, item) in items.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                location.push_str(&format!("[{index}]"));
                write_canonical(item, depth + 1, location, out)?;
                location.truncate(parent_len);
            }
            out.push(']');
        }
        Some(b'"') => write_string(decode(text, location)?, out),
        _ => out.push_str(text),
    }
    Ok(())
}

fn write_string(text: String, out: &mut String) {
    out.push_str(&serde_json::Value::String(text).to_string());
}

fn decode<'a, T: Deserialize<'a>>(json: &'a str, location: &str) -> Result<T, ManifestError> {
    serde_json::from_str(json)
        .map_err(|error| ManifestError::Invalid(format!("{location}: {error}")))
}

//! The `MoveReport`: counts, every repair, merge and refusal, and the proof
//! that the counts add up.

use serde::Serialize;
use std::collections::BTreeMap;

/// Version of the report schema.
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// What happened to the thing an entry is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The value was fixed with certainty and is in the plan.
    Repaired,
    /// Folded into another row or object.
    Merged,
    /// In the plan but a person must decide; uncertain fields are null.
    NeedsHuman,
    /// Not in the plan.
    NotMoved,
    /// A decision that applies to a whole file, or information.
    Note,
}

macro_rules! codes {
    ($( $name:ident => ($slug:literal, $outcome:ident, $problem:literal, $action:literal, $why:literal) ),+ $(,)?) => {
        /// Every kind of thing the mover can report.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Code { $( #[allow(missing_docs)] $name ),+ }
        impl Code {
            /// Machine name.
            pub fn slug(self) -> &'static str { match self { $( Code::$name => $slug ),+ } }
            /// Default outcome.
            pub fn outcome(self) -> Outcome { match self { $( Code::$name => Outcome::$outcome ),+ } }
            /// What was wrong.
            pub fn problem(self) -> &'static str { match self { $( Code::$name => $problem ),+ } }
            /// What was done.
            pub fn action(self) -> &'static str { match self { $( Code::$name => $action ),+ } }
            /// Why that was the right thing to do.
            pub fn why(self) -> &'static str { match self { $( Code::$name => $why ),+ } }
            /// All codes.
            pub fn all() -> &'static [Code] { &[ $( Code::$name ),+ ] }
        }
    };
}

codes! {
    FileIgnored => ("file_ignored", Note, "The file is not one the mover knows how to read.", "Ignored.", "Only customers, transactions, products, videos and collections files are part of an export."),
    FileUnreadable => ("file_unreadable", NotMoved, "The file could not be read or is not valid JSON.", "Nothing was taken from it; the plan is marked incomplete.", "Half-reading a broken file would hide what is missing."),
    FileEncoding => ("file_encoding", Note, "The file is not plain UTF-8.", "Decoded it as stated in the detail.", "A byte-order mark or UTF-16 is unambiguous; bytes that are not UTF-8 are read as Windows-1252, which is what spreadsheets write."),
    FileDelimiter => ("file_delimiter", Note, "The file does not use commas between fields.", "Read it with the delimiter under which the header row is recognised.", "Spreadsheets in many locales save with semicolons or tabs; the header settles which."),
    FileDateOrder => ("file_date_order", Note, "The file writes dates like 3/4/25, where day and month can swap.", "Decided the order once for the whole file from the dates that can only be read one way.", "One program wrote the file, so one order applies; deciding per row would be guessing."),
    FileNoHeader => ("file_no_header", NotMoved, "The first row is not a recognisable header (no email column).", "No row of this file was moved.", "Without column names the meaning of each field would be a guess."),
    ColumnMissing => ("column_missing", Note, "A documented column is absent.", "Rows are read without it; anything that depends on it is flagged row by row.", "A missing column is missing information, not an empty value."),
    ColumnDuplicated => ("column_duplicated", Note, "The same column appears more than once.", "Used the value when all copies agree; rows where they differ are flagged.", "Two different values for one field cannot both be right."),
    ColumnUnknown => ("column_unknown", Note, "The file has columns the mover does not use.", "Ignored them.", "They are not needed for videos, members or renewals."),
    NaiveZoneMissing => ("time_zone_missing", Note, "Times in this file carry no time zone and none was given for the file.", "Every such time is flagged where it matters; none was converted.", "Assuming UTC or Eastern time would shift every renewal by hours without any sign of it."),
    NaiveZoneApplied => ("time_zone_applied", Note, "Times in this file carry no time zone.", "Read them in the zone the operator gave for this file.", "The operator stated the zone; times that fall in a clock-change hour are still flagged."),
    PreambleSkipped => ("line_before_header", Note, "There is a line above the header row (a title or a note).", "Skipped it.", "It has no columns to read; the header row was found below it."),
    HeaderRepeated => ("header_repeated", Note, "The header row appears again inside the file.", "Skipped the repeated header row.", "It is what joining two exports leaves behind and carries no customer."),
    TrailingDelimiters => ("trailing_delimiters", Note, "Rows carry extra empty fields at the end.", "Dropped the empty extra fields.", "Spreadsheets pad rows this way; empty padding holds no data."),
    RowTruncated => ("row_possibly_truncated", NeedsHuman, "The file stops without a final line break and the last row may be cut off.", "Flagged everything read from that row.", "A value cut short can still look valid (an email or a date missing its end)."),
    RowTooFewFields => ("row_too_few_fields", NeedsHuman, "The row has fewer fields than the header.", "Read the fields that are there; whatever is missing is flagged.", "Which columns the row lost cannot be known for certain."),
    RowMisaligned => ("row_possibly_misaligned", NeedsHuman, "Several typed columns of the row hold values that cannot belong there (a status in a date column, and the like).", "Read the row as it stands and flagged everything read from it.", "The row has probably slipped by a column; nothing in it can be trusted to be in its place."),
    RowAmbiguous => ("row_ambiguous_fields", NeedsHuman, "The row has more fields than the header and more than one way to put them back; the readings agree on the email address only.", "Kept the member by email address and flagged everything else read from the row.", "The address is certain; which value belongs to which column is not."),
    RowTooManyFields => ("row_too_many_fields", NotMoved, "The row has more fields than the header and no reading of it keeps the typed columns valid, or the readings disagree on the email address.", "The row was not moved.", "Whose row it is cannot be established."),
    RowFieldsRejoined => ("row_fields_rejoined", Repaired, "A field contained the delimiter without quotes, splitting the row into too many fields.", "Rejoined the split field.", "Exactly one way of rejoining makes every typed column valid (email, ids, dates, status)."),
    RowLinesRejoined => ("row_lines_rejoined", Repaired, "A field contained a line break without quotes, splitting the row over two lines.", "Rejoined the two lines.", "The two halves together have exactly the header's field count and every typed column is valid."),
    RowStrayQuote => ("row_stray_quote", NeedsHuman, "A quote character in the row has no partner.", "Read the row with quotes taken literally and flagged it.", "Pairing it with a quote on a later line would swallow other customers' rows."),
    RowNonUtf8 => ("row_non_utf8", Repaired, "The row contains bytes that are not UTF-8.", "Decoded the row as Windows-1252.", "Windows-1252 is what a spreadsheet writes for accented letters; every byte has exactly one reading."),
    RowColumnsDisagree => ("row_duplicate_columns_disagree", NeedsHuman, "Two copies of the same column hold different values in this row.", "Flagged whatever depends on that column.", "There is no way to know which copy is right."),
    EmailMissing => ("email_missing", NotMoved, "The row has no email address.", "The row was not moved.", "A member cannot sign in or be matched without an email."),
    EmailInvalid => ("email_invalid", NotMoved, "The email address is not a valid address.", "The row was not moved.", "Correcting an address by hand-rule could deliver someone's access to a stranger."),
    CustomerIdUnusable => ("customer_id_unusable", Repaired, "The customer id is missing or was turned into scientific notation by a spreadsheet.", "The member is identified by email instead; the id was not reconstructed.", "Scientific notation has rounded digits away; the email is intact and unique."),
    CustomerIdConflict => ("customer_id_conflict", NeedsHuman, "One customer id appears with different email addresses.", "Kept each address as its own member and flagged them.", "Either the id column is damaged or the member changed address; a person must say which."),
    MemberMerged => ("member_merged", Merged, "The same email address (after normalisation) appears under different customer ids or spellings.", "Merged into one member holding all of their products.", "Identical after trimming and lower-casing means the same mailbox; plus-tags and dots are never removed."),
    MemberFieldConflict => ("member_field_conflict", Note, "Rows of the same member disagree on a detail.", "Kept the first value; marketing consent is kept only if every row agrees on yes.", "Names are not critical; consent must not be assumed."),
    DuplicateRow => ("duplicate_row", Merged, "The row repeats an earlier row of the same member and product.", "Merged into the earlier row.", "Both rows say the same thing."),
    ConflictingRows => ("conflicting_rows", NeedsHuman, "Rows for the same member and product disagree on status, interval or date.", "Kept one subscription with its dates empty and flagged it.", "Choosing either row could set a wrong renewal date."),
    ProductIdUnusable => ("product_id_unusable", Repaired, "The product id is missing or damaged.", "Matched the product by its name.", "Exactly one product in the export has that name."),
    ProductUnknown => ("product_unknown", NeedsHuman, "The product of this row cannot be matched to a product in the export.", "Kept the entitlement without a plan and flagged it.", "The member's dates are intact but what they pay for is not known."),
    StatusUnknown => ("status_unknown", NeedsHuman, "The status is missing or not one the mover knows.", "Kept the subscription with status unknown, no renewal, and flagged it.", "Whether to charge the member depends entirely on the status."),
    FrequencyUnknown => ("frequency_unknown", NeedsHuman, "The billing frequency is missing or not one the mover knows.", "Kept the row without a plan and flagged it.", "The interval decides what the member is charged and when."),
    KindUnknown => ("entitlement_kind_unknown", NeedsHuman, "The row does not say whether it is a subscription, a purchase or a rental.", "Kept it as a subscription with status unknown and flagged it.", "Treating a purchase as a subscription would start charging someone."),
    DateUnusable => ("date_unusable", NeedsHuman, "The end/renewal date cannot be turned into an exact instant.", "Left the date empty, kept the calendar date as a hint when certain, and flagged it.", "A renewal date that is nearly right is worse than one that is plainly missing."),
    DateFromTransactions => ("date_from_transactions", Repaired, "The date in the customers file is unusable.", "Took the next renewal from the transactions file.", "The transactions file gives an exact instant for the same member and product."),
    DateConflictTransactions => ("date_conflicts_with_transactions", NeedsHuman, "The customers file and the transactions file give different dates.", "Left the date empty and flagged it.", "Two exact but different dates cannot both be the renewal."),
    DateMissing => ("date_missing", NeedsHuman, "A subscription that renews or ends has no date.", "Left the date empty and flagged it.", "The member would otherwise be charged at an invented time or lose access early."),
    RenewalInPast => ("renewal_in_past", Note, "The renewal date is earlier than the export time.", "Kept the date exactly as exported.", "It is what the source says; the member is overdue and would be charged at once, so someone should look before cut-over."),
    CreatedDateDegraded => ("created_date_degraded", Note, "The member's creation time is not an exact instant.", "Kept the calendar date when certain, otherwise left it empty.", "Creation time does not affect access or billing, so the member is still moved."),
    OptInUnknown => ("marketing_opt_in_unknown", Repaired, "Marketing consent is missing or unreadable.", "Stored as not consenting.", "Consent must be positively known."),
    PlatformUnknown => ("platform_unknown", Note, "The billing platform is missing or not one the mover knows.", "Stored as unknown; billing is treated as not movable.", "Only a known web/Stripe subscription can be charged again."),
    ProviderIdInvalid => ("provider_customer_id_invalid", Note, "The payment-provider customer id is not in the expected form.", "Dropped it; the member will have to enter a card.", "Attaching a card through a damaged id could charge the wrong person."),
    SubDamagedRow => ("subscription_from_damaged_row", NeedsHuman, "The row this subscription comes from is damaged (see the row's own entry).", "Kept the subscription with its dates empty and flagged it.", "No value read from a damaged row can be trusted to be in the right column."),
    MemberOnlyDamagedRows => ("member_only_in_damaged_rows", NeedsHuman, "Every row of this member is damaged.", "Kept the member by email address only and flagged them.", "The address itself may be cut short or shifted from another column."),
    MemberNameUnreadable => ("member_name_unreadable", NeedsHuman, "The member's name fields were split by an unquoted delimiter and cannot be told apart.", "Left the name empty and flagged the member.", "Email, product, status and dates are unaffected; only the name is uncertain."),
    RentalExpired => ("rental_expired", NotMoved, "The rental ended before the export time.", "Not moved.", "It grants no access any more."),
    VideoNoId => ("video_no_id", NotMoved, "The video object has no id.", "Not moved.", "Without an id it cannot be matched on a second pass or referenced by a collection."),
    VideoNoTitle => ("video_no_title", NeedsHuman, "The video has no title.", "Moved with an empty title and flagged.", "A title cannot be invented."),
    VideoNoDuration => ("video_no_duration", NeedsHuman, "The video has no usable duration.", "Moved with an empty duration and flagged.", "The length will be known once the file is ingested."),
    VideoNoSource => ("video_no_source", NeedsHuman, "The export lists no file or files address for the video.", "Moved without a source reference and flagged.", "The file must be fetched by hand from Vimeo."),
    VideoAccessDefaulted => ("video_access_defaulted", Note, "The export does not say whether the video is free or paid.", "Made it paid.", "Paid is the safe side: nothing is given away by mistake."),
    VideoDuplicate => ("video_duplicate", Merged, "The same video appears more than once (overlapping pages).", "Kept one copy.", "The copies are identical."),
    VideoConflict => ("video_conflict", NeedsHuman, "The same video id appears with different content.", "Kept the copy with the later update time when there is one, otherwise the first, and flagged it.", "Pages fetched at different times can disagree."),
    VideoMissing => ("video_missing_from_export", NotMoved, "A collection refers to a video that is not in the export.", "Kept the position in the collection, marked absent.", "The video cannot be moved until it is exported; its place in the order is preserved."),
    CollectionNoId => ("collection_no_id", NotMoved, "The collection object has no id.", "Not moved.", "Without an id it cannot be matched on a second pass."),
    CollectionDuplicate => ("collection_duplicate", Merged, "The same collection appears more than once.", "Kept one copy.", "Overlapping pages."),
    CollectionItemsMissing => ("collection_items_missing", NeedsHuman, "The collection says it has items but the export does not list them, or lists fewer.", "Moved the collection with the items that are listed and flagged it.", "The order of what is missing cannot be reconstructed."),
    CollectionItemUnknown => ("collection_item_unknown", NeedsHuman, "An item of the collection is neither a recognisable video nor a collection.", "Skipped the item and flagged the collection.", "It cannot be placed without knowing what it is."),
    ProductNoId => ("product_no_id", NotMoved, "The product object has no id.", "Not moved.", "Subscriptions refer to products by id."),
    ProductDuplicate => ("product_duplicate", Merged, "The same product appears more than once.", "Kept one copy.", "Overlapping pages."),
    ProductNoPrice => ("product_no_price", NeedsHuman, "The product has no price.", "Moved without plans and flagged.", "A price cannot be invented."),
    PriceRepaired => ("price_repaired", Repaired, "The price has no integer cents value, only display text.", "Read the display text.", "The text has an explicit decimal part or currency sign, so there is one reading."),
    PriceUnusable => ("price_unusable", NeedsHuman, "The price cannot be read without guessing.", "Left the price empty and flagged the plan.", "A bare number could be units or cents."),
    PriceCurrencyMismatch => ("price_currency_mismatch", NeedsHuman, "The currency code and the currency sign in the display text disagree.", "Left the price empty and flagged the plan.", "Charging the right number in the wrong currency is still a wrong charge."),
    JsonPageMissing => ("json_page_missing", NotMoved, "A page of the list is missing from the export.", "Marked the plan incomplete.", "Whatever was on that page is not in the export and must be fetched again."),
    JsonPageDuplicate => ("json_page_duplicate", Note, "The same page appears twice.", "Read it once more; repeated objects are merged.", "Overlap loses nothing."),
    JsonTotalMismatch => ("json_total_mismatch", NotMoved, "The list says it has more objects than the export contains.", "Marked the plan incomplete.", "Something was not exported."),
    JsonNullEntry => ("json_null_entry", NotMoved, "A list contains a null or non-object entry.", "Skipped it.", "It carries no data."),
    TxRowUnusable => ("transaction_row_unusable", Note, "A transactions row cannot be matched to a member and product, or its renewal date is unusable.", "Not used for cross-checking.", "The transactions file is a second opinion only."),
}

/// What an entry is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum Entity {
    File,
    Row,
    Video,
    Collection,
    Product,
    Plan,
    Member,
    Subscription,
    Purchase,
}

/// One reported fact.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    /// What it is about.
    pub entity: Entity,
    /// What happened.
    pub outcome: Outcome,
    /// Machine code.
    pub code: &'static str,
    /// Finer reason (for dates: `date_only`, `no_time_zone`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// File the row or object came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Physical line (CSV) or index within the page (JSON), 1-based.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// Source id or email identifying the thing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    /// The offending value or other specifics.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// What was wrong.
    pub problem: &'static str,
    /// What was done.
    pub action: &'static str,
    /// Why.
    pub why: &'static str,
}

/// Per-file facts.
#[derive(Debug, Clone, Serialize, Default)]
pub struct FileReport {
    /// File name within the bundle.
    pub name: String,
    /// `customers`, `transactions`, `products`, `videos`, `collections`,
    /// `collection_items`, `manifest` or `ignored`.
    pub kind: String,
    /// Encoding (CSV).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    /// Delimiter (CSV).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<String>,
    /// Physical lines (CSV).
    pub physical_lines: u64,
    /// Blank lines (CSV).
    pub blank_lines: u64,
    /// Data rows (CSV) or objects (JSON).
    pub rows: u64,
    /// Day/month decision for the file, when it has slash dates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_order: Option<String>,
}

/// Counts for one kind of thing. `input == planned + merged + not_moved`.
#[derive(Debug, Clone, Copy, Serialize, Default, PartialEq, Eq)]
pub struct Tally {
    /// Objects or rows read.
    pub input: u64,
    /// Distinct things in the plan.
    pub planned: u64,
    /// Of `planned`, how many need a person.
    pub planned_needing_human: u64,
    /// Inputs folded into another (duplicates, further rows of one member).
    pub merged: u64,
    /// Inputs not in the plan; each has a report entry.
    pub not_moved: u64,
    /// Whether the equation holds.
    pub balanced: bool,
}

impl Tally {
    /// Recompute `balanced`.
    pub fn check(&mut self) {
        self.balanced = self.input == self.planned + self.merged + self.not_moved;
    }
}

/// Counts for entitlements. `input_rows == subscriptions_planned +
/// purchases_planned + rows_merged + rows_without_entitlement + not_moved`.
#[derive(Debug, Clone, Copy, Serialize, Default, PartialEq, Eq)]
pub struct EntitlementTally {
    /// Customer rows read.
    pub input_rows: u64,
    /// Subscriptions in the plan.
    pub subscriptions_planned: u64,
    /// Of those, how many need a person.
    pub subscriptions_needing_human: u64,
    /// Of those, how many carry an exact next renewal.
    pub renewals_exact: u64,
    /// Purchases and rentals in the plan.
    pub purchases_planned: u64,
    /// Rows merged into an earlier row of the same member and product.
    pub rows_merged: u64,
    /// Rows of members who hold no product (followers).
    pub rows_without_entitlement: u64,
    /// Rows not in the plan; each has a report entry.
    pub not_moved: u64,
    /// Subscriptions whose billing cannot be moved (app-store billing, or no
    /// provider customer id).
    pub billing_not_movable: u64,
    /// Whether the equation holds.
    pub balanced: bool,
}

/// The proof that nothing vanished.
#[derive(Debug, Clone, Copy, Serialize, Default, PartialEq, Eq)]
pub struct Reconciliation {
    /// Video objects.
    pub videos: Tally,
    /// Collection objects.
    pub collections: Tally,
    /// Product objects.
    pub products: Tally,
    /// Customer rows against members.
    pub members: Tally,
    /// Customer rows against subscriptions and purchases.
    pub entitlements: EntitlementTally,
    /// Every equation holds.
    pub all_balanced: bool,
}

/// The report.
#[derive(Debug, Clone, Serialize, Default)]
pub struct MoveReport {
    /// Schema version.
    pub schema_version: u32,
    /// Tenant.
    pub tenant: String,
    /// Export time used for "in the past" checks, if one was given.
    pub as_of: Option<String>,
    /// Whether the export is complete as far as can be told.
    pub complete: bool,
    /// Files seen.
    pub files: Vec<FileReport>,
    /// The reconciliation.
    pub reconciliation: Reconciliation,
    /// Number of entries by outcome.
    pub by_outcome: BTreeMap<String, u64>,
    /// Number of entries by code (and reason).
    pub by_code: BTreeMap<String, u64>,
    /// Every repair, merge, flag and refusal.
    pub entries: Vec<Entry>,
    /// When set, `add` records nothing (used for look-ahead passes).
    #[serde(skip)]
    pub quiet: bool,
}

impl MoveReport {
    /// Add an entry with the code's default outcome.
    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        entity: Entity,
        code: Code,
        reason: Option<&'static str>,
        file: Option<&str>,
        line: Option<u64>,
        source_ref: Option<&str>,
        detail: impl Into<String>,
    ) {
        if self.quiet {
            return;
        }
        let outcome = code.outcome();
        let key = match reason {
            Some(r) => format!("{}:{}", code.slug(), r),
            None => code.slug().to_string(),
        };
        *self.by_code.entry(key).or_insert(0) += 1;
        let ok = match outcome {
            Outcome::Repaired => "repaired",
            Outcome::Merged => "merged",
            Outcome::NeedsHuman => "needs_human",
            Outcome::NotMoved => "not_moved",
            Outcome::Note => "note",
        };
        *self.by_outcome.entry(ok.to_string()).or_insert(0) += 1;
        let mut detail: String = detail.into();
        if detail.len() > 200 {
            let mut cut = 200;
            while !detail.is_char_boundary(cut) {
                cut -= 1;
            }
            detail.truncate(cut);
            detail.push('\u{2026}');
        }
        self.entries.push(Entry {
            entity,
            outcome,
            code: code.slug(),
            reason,
            file: file.map(str::to_string),
            line,
            source_ref: source_ref.map(str::to_string),
            detail,
            problem: code.problem(),
            action: code.action(),
            why: code.why(),
        });
    }

    /// Whether any entry has this code.
    pub fn has(&self, code: Code) -> bool {
        self.entries.iter().any(|e| e.code == code.slug())
    }
}

//! TOML an Ort und Stelle ändern und das Ergebnis prüfen.
//!
//! # Regel
//! Jede Änderung läuft doppelt: im `toml_edit`-Dokument, das Kommentare und
//! Form behält, und in einer einfachen Tabelle aus demselben Ausgangstext.
//! [`Document::text`] liest das geänderte Dokument neu und vergleicht beide.
//! Weicht irgendein anderer Schlüssel ab oder steht ein zu entfernender noch
//! da, gibt es kein Ergebnis. Einzige Ausnahme: ein Abschnitt, den diese
//! Änderung geleert hat, darf fehlen oder leer sein. Andere leere Abschnitte
//! bleiben, denn `[internal_models.x]` ohne Inhalt heißt „Hauptmodell“.

use std::collections::BTreeSet;

use harw_config::ConfigWriter;
use toml::{Table as Plain, Value as PlainValue};
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, TableLike, Value};

/// Warum ein Dokument nicht geändert wird. Bewusst ohne Einzelheiten aus dem
/// Text: er kann Zugangsdaten enthalten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditError {
    /// Kein gültiges TOML.
    Syntax,
    /// Eine Stelle hat eine Form, die hier nicht geändert wird.
    Shape,
    /// Das Ergebnis weicht vom erwarteten ab.
    Mismatch,
}

type EditResult<T> = Result<T, EditError>;

/// Ein Dokument in Arbeit.
pub(super) struct Document {
    doc: DocumentMut,
    expected: Plain,
    /// Abschnitte, die eine Änderung geleert hat.
    emptied: BTreeSet<String>,
}

impl Document {
    pub(super) fn parse(text: &str) -> EditResult<Self> {
        Ok(Self {
            doc: text.parse().map_err(|_| EditError::Syntax)?,
            expected: plain(text)?,
            emptied: BTreeSet::new(),
        })
    }

    /// Setzt `feld` oder `abschnitt.feld`; ein Inline-Abschnitt behält seine
    /// übrigen Felder.
    pub(super) fn set(&mut self, key: &str, value: PlainValue) -> EditResult<()> {
        let Some((section, field)) = key.split_once('.') else {
            set_item(self.doc.as_table_mut(), key, &value)?;
            self.expected.insert(key.to_owned(), value);
            return Ok(());
        };
        if !self.doc.contains_key(section) {
            self.doc.insert(section, Item::Table(Table::new()));
        }
        let table = self
            .doc
            .get_mut(section)
            .and_then(Item::as_table_like_mut)
            .ok_or(EditError::Shape)?;
        set_item(table, field, &value)?;
        self.expected
            .entry(section.to_owned())
            .or_insert_with(|| PlainValue::Table(Plain::new()))
            .as_table_mut()
            .ok_or(EditError::Shape)?
            .insert(field.to_owned(), value);
        Ok(())
    }

    /// Entfernt `feld` oder `abschnitt.feld`. Ein fehlender Schlüssel ist kein
    /// Fehler.
    pub(super) fn remove(&mut self, key: &str) -> EditResult<()> {
        let Some((section, field)) = key.split_once('.') else {
            self.doc.remove(key);
            self.expected.remove(key);
            return Ok(());
        };
        let Some(item) = self.doc.get_mut(section) else {
            return Ok(());
        };
        item.as_table_like_mut()
            .ok_or(EditError::Shape)?
            .remove(field);
        let fields = self
            .expected
            .get_mut(section)
            .and_then(PlainValue::as_table_mut)
            .ok_or(EditError::Shape)?;
        if fields.remove(field).is_some() && fields.is_empty() {
            self.emptied.insert(section.to_owned());
        }
        Ok(())
    }

    /// Gleicht die Textliste `key` an `wanted` an. Bleibt die Reihenfolge der
    /// vorhandenen Einträge, behalten sie ihre Zeilen und Kommentare.
    pub(super) fn set_list(&mut self, key: &str, wanted: &[String]) -> EditResult<()> {
        match self.doc.get_mut(key).and_then(Item::as_array_mut) {
            Some(array) => sync_array(array, wanted),
            None => set_item(self.doc.as_table_mut(), key, &text_list(wanted))?,
        }
        self.expected.insert(key.to_owned(), text_list(wanted));
        Ok(())
    }

    /// Position des Eintrags von `[[list]]`, dessen Textfelder alle `matches`
    /// entsprechen.
    pub(super) fn entry(&self, list: &str, matches: &[(&str, &str)]) -> Option<usize> {
        self.expected
            .get(list)?
            .as_array()?
            .iter()
            .position(|entry| {
                matches.iter().all(|(field, wanted)| {
                    entry.get(field).and_then(PlainValue::as_str) == Some(*wanted)
                })
            })
    }

    /// Feldnamen eines Eintrags.
    pub(super) fn entry_fields(&self, list: &str, index: usize) -> Vec<String> {
        self.expected
            .get(list)
            .and_then(PlainValue::as_array)
            .and_then(|entries| entries.get(index))
            .and_then(PlainValue::as_table)
            .map(|entry| entry.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Hängt einen Eintrag an `[[list]]` an und liefert seine Position.
    pub(super) fn push_entry(
        &mut self,
        list: &str,
        fields: Vec<(&str, PlainValue)>,
    ) -> EditResult<usize> {
        let mut entry = Table::new();
        for (field, value) in &fields {
            let item = match value {
                PlainValue::Table(inner) => {
                    let mut section = Table::new();
                    for (key, value) in inner {
                        section.insert(key, Item::Value(edit_value(value)?));
                    }
                    Item::Table(section)
                }
                value => Item::Value(edit_value(value)?),
            };
            entry.insert(field, item);
        }

        let empty_inline = self
            .doc
            .get(list)
            .and_then(Item::as_array)
            .is_some_and(|array| array.is_empty());
        if empty_inline {
            self.doc.remove(list);
        }
        if !self.doc.contains_key(list) {
            self.doc
                .insert(list, Item::ArrayOfTables(ArrayOfTables::new()));
        }
        self.doc
            .get_mut(list)
            .and_then(Item::as_array_of_tables_mut)
            .ok_or(EditError::Shape)?
            .push(entry);

        let entries = self
            .expected
            .entry(list.to_owned())
            .or_insert_with(|| PlainValue::Array(Vec::new()))
            .as_array_mut()
            .ok_or(EditError::Shape)?;
        entries.push(PlainValue::Table(
            fields
                .into_iter()
                .map(|(field, value)| (field.to_owned(), value))
                .collect(),
        ));
        Ok(entries.len() - 1)
    }

    /// Setzt oder entfernt ein Feld eines Eintrags.
    pub(super) fn set_in_entry(
        &mut self,
        list: &str,
        index: usize,
        field: &str,
        value: Option<PlainValue>,
    ) -> EditResult<()> {
        let table = self
            .doc
            .get_mut(list)
            .and_then(Item::as_array_of_tables_mut)
            .and_then(|tables| tables.get_mut(index))
            .ok_or(EditError::Shape)?;
        let entry = self
            .expected
            .get_mut(list)
            .and_then(PlainValue::as_array_mut)
            .and_then(|entries| entries.get_mut(index))
            .and_then(PlainValue::as_table_mut)
            .ok_or(EditError::Shape)?;
        match value {
            Some(value) => {
                set_item(table, field, &value)?;
                entry.insert(field.to_owned(), value);
            }
            None => {
                table.remove(field);
                entry.remove(field);
            }
        }
        Ok(())
    }

    /// Entfernt einen Eintrag; mit dem letzten verschwindet die ganze Liste.
    pub(super) fn remove_entry(&mut self, list: &str, index: usize) -> EditResult<()> {
        let tables = self
            .doc
            .get_mut(list)
            .and_then(Item::as_array_of_tables_mut)
            .ok_or(EditError::Shape)?;
        let entries = self
            .expected
            .get_mut(list)
            .and_then(PlainValue::as_array_mut)
            .ok_or(EditError::Shape)?;
        if index >= tables.len() || tables.len() != entries.len() {
            return Err(EditError::Shape);
        }
        tables.remove(index);
        entries.remove(index);
        if entries.is_empty() {
            self.doc.remove(list);
            self.expected.remove(list);
        }
        Ok(())
    }

    /// Der geänderte Text, geprüft gegen den erwarteten Stand.
    pub(super) fn text(&self) -> EditResult<String> {
        let text = self.doc.to_string();
        check_result(&text, &self.expected, &self.emptied)?;
        Ok(text)
    }
}

/// Vergleicht `text` mit `expected`; Abschnitte aus `emptied` dürfen fehlen
/// oder leer sein.
pub(super) fn check_result(
    text: &str,
    expected: &Plain,
    emptied: &BTreeSet<String>,
) -> EditResult<()> {
    let mut found = plain(text)?;
    let mut expected = expected.clone();
    for table in [&mut found, &mut expected] {
        for key in emptied {
            let empty = table
                .get(key)
                .and_then(PlainValue::as_table)
                .is_some_and(|section| section.is_empty());
            if empty {
                table.remove(key);
            }
        }
    }
    if found == expected {
        Ok(())
    } else {
        Err(EditError::Mismatch)
    }
}

/// Überträgt den fertigen Text `after` in einen gesperrten Schreiber und prüft
/// dessen Dokument. Der Schreiber trennt Schlüssel am Punkt und kennt keine
/// Inline-Abschnitte; deshalb gehen nur ganze Schlüssel der obersten Ebene
/// hinein.
pub(super) fn transfer(writer: &mut ConfigWriter, after: &str) -> EditResult<()> {
    let target: DocumentMut = after.parse().map_err(|_| EditError::Syntax)?;
    let before = plain(&writer.document())?;
    let expected = plain(after)?;
    if before
        .keys()
        .chain(expected.keys())
        .any(|key| key.contains('.'))
    {
        return Err(EditError::Shape);
    }
    for key in before.keys().filter(|key| !expected.contains_key(*key)) {
        writer.remove_value(key);
    }
    for (key, item) in target.iter() {
        writer
            .set_value(key, item.clone())
            .map_err(|_| EditError::Shape)?;
    }
    check_result(&writer.document(), &expected, &BTreeSet::new())
}

/// `true`, wenn beide Texte dieselben Werte enthalten.
pub(super) fn same_values(left: &str, right: &str) -> bool {
    matches!((plain(left), plain(right)), (Ok(left), Ok(right)) if left == right)
}

pub(super) fn text_list(items: &[String]) -> PlainValue {
    PlainValue::Array(items.iter().cloned().map(PlainValue::String).collect())
}

fn plain(text: &str) -> EditResult<Plain> {
    toml::from_str(text).map_err(|_| EditError::Syntax)
}

/// Setzt `key` in `table`. Eine vorhandene Tabelle wird Feld für Feld
/// angeglichen, ein vorhandener Wert behält seine Umgebung.
fn set_item(table: &mut dyn TableLike, key: &str, value: &PlainValue) -> EditResult<()> {
    if let PlainValue::Table(fields) = value
        && let Some(existing) = table.get_mut(key).and_then(Item::as_table_like_mut)
    {
        let stale: Vec<String> = existing
            .iter()
            .map(|(field, _)| field.to_owned())
            .filter(|field| !fields.contains_key(field))
            .collect();
        for field in stale {
            existing.remove(&field);
        }
        for (field, value) in fields {
            set_item(existing, field, value)?;
        }
        return Ok(());
    }
    let mut fresh = edit_value(value)?;
    if let Some(Item::Value(old)) = table.get_mut(key) {
        if same_scalar(old, value) {
            // Die Schreibweise der Datei bleibt.
            return Ok(());
        }
        *fresh.decor_mut() = old.decor().clone();
        *old = fresh;
        return Ok(());
    }
    table.insert(key, Item::Value(fresh));
    Ok(())
}

fn same_scalar(old: &Value, new: &PlainValue) -> bool {
    match new {
        PlainValue::String(text) => old.as_str() == Some(text.as_str()),
        PlainValue::Integer(number) => old.as_integer() == Some(*number),
        PlainValue::Boolean(flag) => old.as_bool() == Some(*flag),
        _ => false,
    }
}

fn edit_value(value: &PlainValue) -> EditResult<Value> {
    Ok(match value {
        PlainValue::String(text) => Value::from(text.as_str()),
        PlainValue::Integer(number) => Value::from(*number),
        PlainValue::Float(number) => Value::from(*number),
        PlainValue::Boolean(flag) => Value::from(*flag),
        PlainValue::Array(items) => {
            let mut array = Array::new();
            for item in items {
                array.push(edit_value(item)?);
            }
            Value::Array(array)
        }
        PlainValue::Table(fields) => {
            let mut table = InlineTable::new();
            for (field, value) in fields {
                table.insert(field, edit_value(value)?);
            }
            Value::InlineTable(table)
        }
        PlainValue::Datetime(_) => return Err(EditError::Shape),
    })
}

fn sync_array(array: &mut Array, wanted: &[String]) {
    array.retain(|value| {
        value
            .as_str()
            .is_some_and(|text| wanted.iter().any(|item| item == text))
    });
    let kept: Vec<String> = array
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let rest = if wanted.starts_with(&kept) {
        &wanted[kept.len()..]
    } else {
        array.clear();
        wanted
    };
    // Mehrzeilige Listen bleiben mehrzeilig: nur der Umbruch samt Einzug wird
    // übernommen, nie ein Kommentar.
    let indent = array
        .iter()
        .last()
        .and_then(|value| value.decor().prefix())
        .and_then(|prefix| prefix.as_str())
        .and_then(|prefix| prefix.rfind('\n').map(|start| prefix[start..].to_owned()));
    for item in rest {
        let mut value = Value::from(item.as_str());
        if let Some(indent) = &indent {
            value.decor_mut().set_prefix(indent.as_str());
        }
        array.push_formatted(value);
    }
}

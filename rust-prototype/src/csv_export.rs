//! CSV downloads with Python's delimiter, BOM, CRLF and spreadsheet-safe text.
use serde_json::Value;

fn clean(value: &str) -> String {
    if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else { value.to_owned() }
}

fn text(row: &Value, name: &str) -> String {
    clean(row[name].as_str().unwrap_or_default())
}

fn numeric(value: &Value) -> String {
    // Python's SQLite REAL values are floats, including the .0 suffix.
    let raw = value.to_string();
    if let Some((mantissa, exponent)) = raw.split_once('e') {
        if let Ok(exp) = exponent.parse::<i32>() {
            return format!("{mantissa}e{exp:+03}");
        }
    }
    raw
}

fn write_row<I,S>(out: &mut String, fields: I)
where I: IntoIterator<Item=S>, S: AsRef<str> {
    for (index, field) in fields.into_iter().enumerate() {
        if index>0 { out.push(';'); }
        let field = field.as_ref();
        if field.contains([';', '"', '\r', '\n']) {
            out.push('"');
            for ch in field.chars() {
                if ch=='"' { out.push('"'); }
                out.push(ch);
            }
            out.push('"');
        } else { out.push_str(field); }
    }
    out.push_str("\r\n");
}

pub fn rooms(rows: &[Value]) -> String {
    let mut out = String::from("\u{feff}");
    write_row(&mut out,["ID","Корпус","Этаж","Кабинет","Тип помещения","Мин. °C","Макс. °C","Состояние","Привязка MAX","Пользователи MAX"]);
    for row in rows {
        let users = row["max_users"].as_array().map(Vec::as_slice).unwrap_or_default();
        let labels: Vec<String> = users.iter().map(|user| {
            let first = user["first_name"].as_str().unwrap_or_default();
            let last = user["last_name"].as_str().unwrap_or_default();
            let name = [first,last].into_iter().filter(|s|!s.is_empty()).collect::<Vec<_>>().join(" ");
            if name.is_empty() { format!("MAX ID {}",user["user_id"].as_str().unwrap_or_default()) } else {name}
        }).collect();
        write_row(&mut out,[
            numeric(&row["id"]),text(row,"building"),text(row,"floor"),text(row,"name"),text(row,"kind"),
            numeric(&row["min_temp"]),numeric(&row["max_temp"]),
            if row["active"].as_i64().unwrap_or(0)!=0 {"Активен".into()} else {"Отключён".into()},
            if users.is_empty() {"Нет".into()} else {"Есть".into()},
            clean(&labels.join("; ")),
        ]);
    }
    out
}

pub fn readings(rows: &[Value]) -> String {
    let mut out = String::from("\u{feff}");
    write_row(&mut out,["Дата UTC","Корпус","Помещение","Температура °C","Источник","Отправитель"]);
    for row in rows {
        write_row(&mut out,[text(row,"observed_at"),text(row,"building"),text(row,"room_name"),numeric(&row["value"]),
            row["source"].as_str().unwrap_or_default().to_owned(),text(row,"reporter")]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protects_formulas_and_preserves_csv_quoting() {
        for value in ["=1+2","+1","-1","@foo","\tfoo","\rfoo"] {
            assert_eq!(clean(value),format!("'{value}"));
        }
        let mut out=String::new();
        write_row(&mut out,["plain","a;b","a\"b","a\nb"]);
        assert_eq!(out,"plain;\"a;b\";\"a\"\"b\";\"a\nb\"\r\n");
    }
}

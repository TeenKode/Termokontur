//! Excel (XLSX) and PDF report exports matching `termokontur/report_exports.py`.
use super::*;
use axum::http::{header, StatusCode};
use genpdf::{elements, style, Alignment, Document, Element};
use rust_xlsxwriter::{Color, Format, FormatAlign, FormatBorder, Workbook};
use serde_json::Value;
use std::path::{Path, PathBuf};

type Columns = &'static [(&'static str, &'static str, u16)];
// Keep the original order and types: workbook templates and formulas address these cells.
const SHEETS: &[(&str, &str, Columns)] = &[
    (
        "Сдача",
        "daily",
        &[
            ("Дата", "date", 14),
            ("Кабинето-дней", "rooms_total", 19),
            ("С измерениями", "rooms_measured", 18),
            ("Пропуски", "missing", 16),
            ("Ожидают выгрузку", "awaiting", 20),
            ("Охват, %", "coverage", 14),
            ("Средняя, °C", "average", 16),
            ("Вне диапазона", "out_of_range", 19),
            ("Измерений", "readings", 16),
            ("Мин., °C", "minimum", 16),
            ("Макс., °C", "maximum", 16),
        ],
    ),
    (
        "Температура",
        "rooms",
        &[
            ("Здание", "building", 24),
            ("Кабинет", "room", 26),
            ("Дней", "days_total", 12),
            ("Дней с данными", "days_measured", 19),
            ("Пропуски", "days_missing", 14),
            ("Охват, %", "coverage", 14),
            ("Средняя, °C", "average", 17),
            ("Мин., °C", "minimum", 14),
            ("Макс., °C", "maximum", 14),
            ("Дней вне диапазона", "out_of_range_days", 22),
            ("Замеров вне диапазона", "deviations", 23),
        ],
    ),
    (
        "По кабинетам",
        "room_daily",
        &[
            ("Дата", "date", 14),
            ("Здание", "building", 22),
            ("Кабинет", "room", 26),
            ("Средняя, °C", "average", 16),
            ("Мин., °C", "minimum", 16),
            ("Макс., °C", "maximum", 16),
            ("Измерений", "readings", 16),
            ("Отклонений", "deviations", 17),
            ("Вне нормы по среднему", "out_of_range", 25),
            ("Последнее измерение", "measured_at", 30),
            ("Кто передал", "reporter_name", 34),
            ("Средняя влажность, %", "humidity_average", 23),
            ("Мин. влажность, %", "humidity_minimum", 21),
            ("Макс. влажность, %", "humidity_maximum", 21),
            ("Замеров влажности", "humidity_readings", 22),
            ("Ожидается по календарю", "expected", 24),
        ],
    ),
    (
        "Здания",
        "building_daily",
        &[
            ("Дата", "date", 15),
            ("Здание", "building", 25),
            ("Кабинетов", "rooms_total", 16),
            ("С измерениями", "rooms_measured", 19),
            ("Пропуски", "missing", 14),
            ("Охват, %", "coverage", 14),
            ("Средняя, °C", "average", 17),
            ("Минимум, °C", "minimum", 17),
            ("Максимум, °C", "maximum", 17),
            ("Вне нормы", "out_of_range", 16),
            ("Ожидают выгрузку", "awaiting", 20),
        ],
    ),
    (
        "Влажность",
        "building_daily",
        &[
            ("Дата", "date", 15),
            ("Здание", "building", 25),
            ("Средняя влажность, %", "humidity_average", 23),
            ("Минимум, %", "humidity_minimum", 16),
            ("Максимум, %", "humidity_maximum", 16),
            ("Кабинетов с данными", "humidity_rooms", 23),
            ("Замеров", "humidity_readings", 15),
        ],
    ),
    (
        "Сотрудники",
        "staff",
        &[
            ("Сотрудник MAX", "name", 29),
            ("MAX ID", "user_id", 20),
            ("Кабинеты", "rooms", 55),
            ("Закреплено кабинетов", "rooms_count", 23),
            ("Кабинето-дней", "assigned_room_days", 18),
            ("Измерено кабинето-дней", "measured_room_days", 25),
            ("Пропусков в кабинетах", "missing_room_days", 25),
            ("Охват, %", "coverage", 14),
            ("Личных показаний", "authored_readings", 21),
            ("Дней с личным вводом", "days_with_submission", 25),
        ],
    ),
    (
        "Пропуски",
        "missing",
        &[
            ("Дата", "date", 15),
            ("Здание", "building", 30),
            ("Кабинет", "room", 30),
            ("ID кабинета", "room_id", 17),
        ],
    ),
];

fn write_value(
    ws: &mut rust_xlsxwriter::Worksheet,
    row: u32,
    col: u16,
    value: &Value,
    format: &Format,
) -> Result<(), rust_xlsxwriter::XlsxError> {
    match value {
        Value::String(s) => {
            ws.write_string_with_format(row, col, s, format)?;
        }
        Value::Bool(b) => {
            ws.write_string_with_format(row, col, if *b { "Да" } else { "Нет" }, format)?;
        }
        Value::Number(n) => {
            ws.write_number_with_format(
                row,
                col,
                n.as_f64().expect("finite report number"),
                format,
            )?;
        }
        _ => {
            ws.write_blank(row, col, format)?;
        }
    };
    Ok(())
}

fn build_xlsx(report: &Value) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let mut wb = Workbook::new();
    let header = Format::new()
        .set_bold()
        .set_text_wrap()
        .set_font_color(Color::White)
        .set_background_color(Color::RGB(0x176F72))
        .set_align(FormatAlign::VerticalCenter)
        .set_border_bottom(FormatBorder::Thin);
    let row_fmt = [
        Format::new(),
        Format::new().set_background_color(Color::RGB(0xF0F7F7)),
    ];
    let decimal = row_fmt.clone().map(|f| f.set_num_format("0.00"));
    let percent = row_fmt.clone().map(|f| f.set_num_format("0.0\"%\""));
    let ws = wb.add_worksheet();
    ws.set_name("Сводка")?;
    ws.set_column_width(0, 38)?.set_column_width(1, 28)?;
    let title = Format::new()
        .set_bold()
        .set_font_size(16)
        .set_font_color(Color::RGB(0x174C50));
    ws.merge_range(0, 0, 1, 1, "Термоконтур · Отчёт", &title)?;
    let summary = &report["summary"];
    let all_buildings = json!("Все здания");
    let building = if report["building"].as_str().is_some_and(|s| !s.is_empty()) {
        &report["building"]
    } else {
        &all_buildings
    };
    let empty = json!("—");
    let rows = [
        ("Начало периода", &report["from"]),
        ("Конец периода", &report["to"]),
        ("Часовой пояс", &report["timezone"]),
        ("Корпус", building),
        ("Количество кабинетов", &report["rooms_count"]),
        ("Кабинето-дней за период", &summary["rooms_total"]),
        ("Кабинето-дней с измерениями", &summary["rooms_measured"]),
        ("Без показаний", &summary["missing"]),
        ("Ожидают выгрузку", &summary["awaiting"]),
        ("Сдача показаний, %", &summary["coverage"]),
        ("Средняя температура, °C", &summary["average"]),
        ("Средняя влажность, %", &summary["humidity_average"]),
        ("Отклонений по среднесуточной", &summary["out_of_range"]),
        ("Измерений вне порогов", &summary["deviations"]),
    ];
    for (i, (label, value)) in rows.iter().enumerate() {
        let row = i as u32 + 3;
        ws.write_string(row, 0, *label)?;
        write_value(
            ws,
            row,
            1,
            if value.is_null() { &empty } else { value },
            &row_fmt[0],
        )?;
    }
    let note = Format::new()
        .set_text_wrap()
        .set_font_color(Color::RGB(0x53657A));
    ws.merge_range(18, 0, 22, 1, report["note"].as_str().unwrap_or(""), &note)?;
    for (i, key, label) in [
        (24, "minimum", "Минимум за период, °C"),
        (25, "maximum", "Максимум за период, °C"),
    ] {
        ws.write_string(i, 0, label)?;
        write_value(ws, i, 1, &summary[key], &decimal[0])?;
    }
    // Retain the Rust period totals alongside the baseline summary without mixing them
    // into the building-per-day data table.
    for (c, (label, key)) in [
        ("Здание за период", "building"),
        ("Кабинетов", "rooms"),
        ("Средняя, °C", "average"),
        ("Охват, %", "coverage"),
        ("Пропуски", "missing"),
        ("Ожидают выгрузку", "awaiting"),
        ("Вне нормы", "out_of_range"),
    ]
    .iter()
    .enumerate()
    {
        let col = c as u16 + 3;
        ws.set_column_width(col, if c == 0 { 25 } else { 20 })?;
        ws.write_string_with_format(0, col, *label, &header)?;
        for (i, entry) in report["building_summary"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            write_value(ws, i as u32 + 1, col, &entry[*key], &row_fmt[i % 2])?;
        }
    }
    let zone = report["timezone"].as_str().unwrap_or("UTC");
    for &(name, source, columns) in SHEETS {
        let ws = wb.add_worksheet();
        ws.set_name(name)?
            .set_zoom(90)
            .set_freeze_panes(1, 2)?
            .set_row_height(0, 34)?;
        for (j, &(label, _, width)) in columns.iter().enumerate() {
            ws.set_column_width(j as u16, width)?;
            ws.write_string_with_format(0, j as u16, label, &header)?;
        }
        let items = report[source].as_array().map(Vec::as_slice).unwrap_or(&[]);
        for (i, entry) in items.iter().enumerate() {
            for (j, &(_, key, _)) in columns.iter().enumerate() {
                let value = &entry[key];
                let converted;
                let cell = match (key, value) {
                    ("rooms", Value::Array(names)) => {
                        converted = json!(names
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("; "));
                        &converted
                    }
                    ("measured_at", Value::String(s)) => {
                        converted = json!(super::local_time::report_timestamp(zone, s)?);
                        &converted
                    }
                    _ => value,
                };
                let fmt = if key == "coverage" {
                    &percent
                } else if cell.is_f64() {
                    &decimal
                } else {
                    &row_fmt
                };
                write_value(ws, i as u32 + 1, j as u16, cell, &fmt[i % 2])?;
            }
        }
        ws.autofilter(0, 0, items.len().max(1) as u32, columns.len() as u16 - 1)?;
    }
    Ok(wb.save_to_buffer()?)
}

fn find_font_family() -> Option<genpdf::fonts::FontFamily<genpdf::fonts::FontData>> {
    let candidates: Vec<(PathBuf, &str, &str)> = vec![
        (
            PathBuf::from("/usr/share/fonts/truetype/dejavu"),
            "DejaVuSans.ttf",
            "DejaVuSans-Bold.ttf",
        ),
        (
            PathBuf::from("/usr/share/fonts/truetype/liberation2"),
            "LiberationSans-Regular.ttf",
            "LiberationSans-Bold.ttf",
        ),
        (
            PathBuf::from("/usr/share/fonts/truetype/liberation"),
            "LiberationSans-Regular.ttf",
            "LiberationSans-Bold.ttf",
        ),
        (
            PathBuf::from("termokontur/static/fonts"),
            "Manrope.ttf",
            "Manrope.ttf",
        ),
        (
            PathBuf::from("../termokontur/static/fonts"),
            "Manrope.ttf",
            "Manrope.ttf",
        ),
        (
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("termokontur/static/fonts"),
            "Manrope.ttf",
            "Manrope.ttf",
        ),
    ];
    for (dir, regular_name, bold_name) in candidates {
        let reg_path = dir.join(regular_name);
        if reg_path.is_file() {
            let bold_path = if dir.join(bold_name).is_file() {
                dir.join(bold_name)
            } else {
                reg_path.clone()
            };
            let Ok(reg_bytes) = std::fs::read(&reg_path) else {
                continue;
            };
            let Ok(bold_bytes) = std::fs::read(&bold_path) else {
                continue;
            };
            let Ok(reg) = genpdf::fonts::FontData::new(reg_bytes.clone(), None) else {
                continue;
            };
            let Ok(bold) = genpdf::fonts::FontData::new(bold_bytes, None) else {
                continue;
            };
            let Ok(italic) = genpdf::fonts::FontData::new(reg_bytes.clone(), None) else {
                continue;
            };
            let Ok(bold_italic) = genpdf::fonts::FontData::new(reg_bytes, None) else {
                continue;
            };
            return Some(genpdf::fonts::FontFamily {
                regular: reg,
                bold,
                italic,
                bold_italic,
            });
        }
    }
    None
}

const PDF_MISSING_LIMIT: usize = 100;

fn pdf_missing_rows(report: &Value) -> impl Iterator<Item = &Value> {
    report["missing"]
        .as_array()
        .into_iter()
        .flatten()
        .take(PDF_MISSING_LIMIT)
}

fn pdf_metric(value: &Value, suffix: &str) -> String {
    if let Some(n) = value.as_f64() {
        format!("{n}{suffix}")
    } else {
        value.as_str().unwrap_or("—").to_owned()
    }
}

const PDF_PAGE_WIDTH: f64 = 210.0;
const PDF_MARGIN: f64 = 12.0;
const PDF_BODY_WIDTH: f64 = PDF_PAGE_WIDTH - 2.0 * PDF_MARGIN;

// genpdf drops an unbreakable word wider than its column, even on a successful render.
// Add wrap opportunities only where the actual font metrics require them.
fn wrap_pdf_words(doc: &Document, value: &str, style: style::Style, width: f64) -> String {
    let font = doc.font_cache();
    let limit = genpdf::Mm::from(width) - style.char_width(font, ' ');
    let mut used = genpdf::Mm::from(0);
    let mut text = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_whitespace() {
            text.push(' ');
            used = genpdf::Mm::from(0);
        } else {
            let advance = style.char_width(font, c);
            if used + advance > limit {
                text.push(' ');
                used = genpdf::Mm::from(0);
            }
            text.push(c);
            used += advance;
        }
    }
    text
}

fn pdf_table<const N: usize>(
    doc: &mut Document,
    title: &str,
    columns: [(&str, usize); N],
    rows: impl IntoIterator<Item = [String; N]>,
) -> Result<(), Response> {
    doc.push(elements::Break::new(0.5));
    doc.push(elements::Paragraph::new(title).styled(style::Style::new().bold().with_font_size(11)));
    let mut table = elements::TableLayout::new(columns.iter().map(|c| c.1).collect());
    table.set_cell_decorator(elements::FrameCellDecorator::new(true, true, false));
    let total = columns.iter().map(|c| c.1).sum::<usize>() as f64;
    let widths = columns.map(|(_, weight)| PDF_BODY_WIDTH * weight as f64 / total - 2.0);
    let body = style::Style::new().with_font_size(9);
    let bold = body.bold();
    let mut header = table.row();
    for ((label, _), width) in columns.into_iter().zip(widths) {
        header.push_element(
            elements::Paragraph::new(wrap_pdf_words(doc, label, bold, width))
                .styled(bold)
                .padded(1),
        );
    }
    header.push().map_err(|_| pdf_generation_error())?;
    for row in rows {
        let mut output = table.row();
        for (text, width) in row.into_iter().zip(widths) {
            output.push_element(
                elements::Paragraph::new(wrap_pdf_words(doc, &text, body, width))
                    .styled(body)
                    .padded(1),
            );
        }
        output.push().map_err(|_| pdf_generation_error())?;
    }
    doc.push(table);
    Ok(())
}

fn build_pdf(report: &Value) -> Result<Vec<u8>, Response> {
    let Some(family) = find_font_family() else {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Не найдены шрифты для формирования PDF",
        ));
    };
    let mut doc = Document::new(family);
    doc.set_title("Термоконтур · Отчёт");
    doc.set_paper_size(genpdf::Size::new(PDF_PAGE_WIDTH, 297));
    let mut decorator = genpdf::SimplePageDecorator::new();
    decorator.set_margins(PDF_MARGIN);
    doc.set_page_decorator(decorator);

    doc.push(
        elements::Paragraph::new("Термоконтур · Отчёт по температуре")
            .aligned(Alignment::Left)
            .styled(style::Style::new().bold().with_font_size(14)),
    );
    let building = report["building"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("Все здания");
    doc.push(elements::Paragraph::new(format!(
        "Период: {} — {} · Корпус: {} · Пояс: {}",
        report["from"].as_str().unwrap_or(""),
        report["to"].as_str().unwrap_or(""),
        wrap_pdf_words(&doc, building, style::Style::new(), PDF_BODY_WIDTH),
        report["timezone"].as_str().unwrap_or("UTC"),
    )));
    doc.push(elements::Break::new(0.5));

    let s = &report["summary"];
    pdf_table(
        &mut doc,
        "Общие показатели",
        [("Показатель", 2), ("Значение", 1)],
        [
            ("Кабинето-дней", "rooms_total", ""),
            ("С измерениями", "rooms_measured", ""),
            ("Не измерено", "missing", ""),
            ("Ожидают выгрузку", "awaiting", ""),
            ("Охват", "coverage", "%"),
            ("Средняя температура", "average", " °C"),
            ("Средняя влажность", "humidity_average", " %"),
            ("Дней кабинетов вне порогов", "out_of_range", ""),
            ("Отдельных измерений вне порогов", "deviations", ""),
        ]
        .map(|(label, key, suffix)| [label.to_owned(), pdf_metric(&s[key], suffix)]),
    )?;
    pdf_table(
        &mut doc,
        "Сравнение зданий",
        [
            ("Здание", 4),
            ("Охват", 2),
            ("Средняя", 2),
            ("Пропуски", 2),
            ("Откл.", 1),
        ],
        report["building_summary"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                [
                    pdf_metric(&r["building"], ""),
                    pdf_metric(&r["coverage"], "%"),
                    pdf_metric(&r["average"], " °C"),
                    pdf_metric(&r["missing"], ""),
                    pdf_metric(&r["out_of_range"], ""),
                ]
            }),
    )?;
    pdf_table(
        &mut doc,
        "Температура и сдача по кабинетам",
        [
            ("Здание / кабинет", 8),
            ("План", 3),
            ("Сдано", 3),
            ("Охват", 4),
            ("Средняя", 4),
            ("Пропуски", 5),
            ("Откл.", 3),
        ],
        report["rooms"].as_array().into_iter().flatten().map(|r| {
            [
                format!(
                    "{} / {}",
                    pdf_metric(&r["building"], ""),
                    pdf_metric(&r["room"], "")
                ),
                pdf_metric(&r["days_total"], ""),
                pdf_metric(&r["days_measured"], ""),
                pdf_metric(&r["coverage"], "%"),
                pdf_metric(&r["average"], " °C"),
                pdf_metric(&r["days_missing"], ""),
                pdf_metric(&r["out_of_range_days"], ""),
            ]
        }),
    )?;
    if let Some(staff) = report["staff"].as_array().filter(|s| !s.is_empty()) {
        pdf_table(
            &mut doc,
            "Сотрудники MAX",
            [
                ("Сотрудник", 4),
                ("Кабинетов", 2),
                ("Измерено", 2),
                ("Лично", 2),
                ("Пропуски", 2),
            ],
            staff.iter().map(|r| {
                [
                    "name",
                    "rooms_count",
                    "measured_room_days",
                    "authored_readings",
                    "missing_room_days",
                ]
                .map(|key| pdf_metric(&r[key], ""))
            }),
        )?;
    }

    let mut missing = pdf_missing_rows(report).peekable();
    if missing.peek().is_some() {
        pdf_table(
            &mut doc,
            &format!("Пропуски (первые {PDF_MISSING_LIMIT}; полный список в Excel)"),
            [("Дата", 2), ("Здание", 3), ("Кабинет", 3)],
            missing.map(|r| ["date", "building", "room"].map(|key| pdf_metric(&r[key], ""))),
        )?;
    }

    if let Some(note) = report["note"].as_str() {
        doc.push(elements::Break::new(0.5));
        doc.push(elements::Paragraph::new(note).styled(style::Style::new().with_font_size(9)));
    }
    doc.push(elements::Break::new(0.5));
    doc.push(
        elements::Paragraph::new("Термоконтур · Отчёт сформирован из сохранённых данных")
            .styled(style::Style::new().with_font_size(8)),
    );

    let mut out = Vec::new();
    doc.render(&mut out).map_err(|_| pdf_generation_error())?;
    Ok(out)
}

fn pdf_generation_error() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Не удалось сформировать PDF",
    )
}

pub(super) fn export_xlsx(
    conn: &Connection,
    scope: &str,
    now: i64,
    query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let report = match reports_http::build_report(conn, scope, now, query)? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    let bytes = build_xlsx(&report)?;
    let start = report["from"].as_str().unwrap_or("start");
    let end = report["to"].as_str().unwrap_or("end");
    let disp = format!("attachment; filename=\"termokontur-report-{start}-{end}.xlsx\"");
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".to_owned(),
            ),
            (header::CONTENT_DISPOSITION, disp),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        bytes,
    )
        .into_response())
}

pub(super) fn export_pdf(
    conn: &Connection,
    scope: &str,
    now: i64,
    query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let report = match reports_http::build_report(conn, scope, now, query)? {
        Ok(r) => r,
        Err(resp) => return Ok(resp),
    };
    let bytes = match build_pdf(&report) {
        Ok(b) => b,
        Err(resp) => return Ok(resp),
    };
    let start = report["from"].as_str().unwrap_or("start");
    let end = report["to"].as_str().unwrap_or("end");
    let disp = format!("attachment; filename=\"termokontur-report-{start}-{end}.pdf\"");
    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_owned()),
            (header::CONTENT_DISPOSITION, disp),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report() -> Value {
        json!({
            "from": "2026-01-01",
            "to": "2026-01-02",
            "timezone": "UTC",
            "building": "",
            "note": "Тест",
            "summary": {
                "coverage": 50.0,
                "rooms_measured": 1,
                "rooms_total": 2,
                "missing": 1,
                "awaiting": 0,
                "average": 21.5,
                "minimum": 21.5,
                "maximum": 21.5,
                "out_of_range": 0,
                "deviations": 0
            },
            "daily": [],
            "building_summary": [],
            "rooms": [{"building": "Школа", "room": "101", "days_total": 2, "days_measured": 1, "days_missing": 1, "coverage": 50.0, "average": 21.5, "minimum": 21.5, "maximum": 21.5, "out_of_range_days": 0}],
            "room_daily": [],
            "staff": [],
            "missing": []
        })
    }

    use std::io::{Cursor, Read, Write};
    use std::process::{Command, Stdio};

    fn read_xlsx_file(archive: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str) -> String {
        let mut xml = String::new();
        archive
            .by_name(name)
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        xml
    }

    fn cell_value<'a>(xml: &'a str, cell: &str) -> Option<&'a str> {
        let (_, start) = xml.split_once(&format!("<c r=\"{cell}\""))?;
        let (attrs, body) = start.split_once('>')?;
        if attrs.ends_with('/') {
            return None;
        }
        let (body, _) = body.split_once("</c>")?;
        let (_, value) = body.split_once("<v>")?;
        value.split_once("</v>").map(|(v, _)| v)
    }

    fn text_cell<'a>(shared: &'a str, xml: &str, cell: &str) -> &'a str {
        let index: usize = cell_value(xml, cell).unwrap().parse().unwrap();
        let entry = shared.split("<si>").nth(index + 1).unwrap();
        entry
            .split_once("<t>")
            .unwrap()
            .1
            .split_once("</t>")
            .unwrap()
            .0
    }

    #[test]
    fn xlsx_humidity_uses_building_days_and_preserves_room_detail() {
        let mut report = sample_report();
        report["summary"]["humidity_average"] = json!(45.25);
        report["building_daily"] = json!([
            {"date": "2026-01-01", "building": "Школа", "humidity_average": 45.25,
             "humidity_minimum": 40.5, "humidity_maximum": 50.0,
             "humidity_rooms": 2, "humidity_readings": 7},
            {"date": "2026-01-02", "building": "Школа", "humidity_average": null,
             "humidity_minimum": null, "humidity_maximum": null,
             "humidity_rooms": 0, "humidity_readings": 0},
            {"date": "2026-01-01", "building": "Сад", "humidity_average": 61.0,
             "humidity_minimum": 61.0, "humidity_maximum": 61.0,
             "humidity_rooms": 1, "humidity_readings": 3}
        ]);
        report["room_daily"] = json!([
            {"date": "2026-01-01", "building": "Школа", "room": "101",
             "humidity_average": 40.5, "humidity_minimum": 40.5,
             "humidity_maximum": 40.5, "humidity_readings": 4},
            {"date": "2026-01-01", "building": "Школа", "room": "102",
             "humidity_average": 50.0, "humidity_minimum": 50.0,
             "humidity_maximum": 50.0, "humidity_readings": 3}
        ]);

        let mut archive = zip::ZipArchive::new(Cursor::new(build_xlsx(&report).unwrap())).unwrap();
        let workbook = read_xlsx_file(&mut archive, "xl/workbook.xml");
        assert!(workbook.contains("<sheet name=\"Влажность\" sheetId=\"6\""));
        let shared = read_xlsx_file(&mut archive, "xl/sharedStrings.xml");
        let overview = read_xlsx_file(&mut archive, "xl/worksheets/sheet1.xml");
        assert_eq!(text_cell(&shared, &overview, "A15"), "Средняя влажность, %");
        assert_eq!(cell_value(&overview, "B15"), Some("45.25"));

        let wet = read_xlsx_file(&mut archive, "xl/worksheets/sheet6.xml");
        assert_eq!(text_cell(&shared, &wet, "F1"), "Кабинетов с данными");
        assert_eq!(text_cell(&shared, &wet, "A2"), "2026-01-01");
        assert_eq!(text_cell(&shared, &wet, "B2"), "Школа");
        for (cell, value) in [
            ("C2", "45.25"),
            ("D2", "40.5"),
            ("E2", "50"),
            ("F2", "2"),
            ("G2", "7"),
            ("F3", "0"),
            ("G3", "0"),
            ("C4", "61"),
        ] {
            assert_eq!(cell_value(&wet, cell), Some(value), "cell {cell}");
        }
        assert_eq!(text_cell(&shared, &wet, "A3"), "2026-01-02");
        for cell in ["C3", "D3", "E3"] {
            assert_eq!(cell_value(&wet, cell), None, "cell {cell}");
        }
        assert_eq!(text_cell(&shared, &wet, "B4"), "Сад");
        assert!(!wet.contains("<row r=\"5\""));

        let rooms = read_xlsx_file(&mut archive, "xl/worksheets/sheet4.xml");
        assert_eq!(text_cell(&shared, &rooms, "C2"), "101");
        assert_eq!(cell_value(&rooms, "L2"), Some("40.5"));
        assert_eq!(cell_value(&rooms, "O2"), Some("4"));
        assert_eq!(text_cell(&shared, &rooms, "C3"), "102");
        assert_eq!(cell_value(&rooms, "L3"), Some("50"));
    }

    #[test]
    fn historical_excel_coordinates_types_staff_and_local_instant() {
        let mut r = sample_report();
        r["rooms_count"] = json!(2);
        r["timezone"] = json!("Asia/Vladivostok");
        r["daily"] = json!([{"readings":3,"out_of_range":1}]);
        r["rooms"][0]["deviations"] = json!(2);
        r["room_daily"] = json!([{"date":"2026-01-02","deviations":1,"out_of_range":true,
            "measured_at":"2026-01-02T20:30:00+00:00","reporter_name":"Тест"}]);
        r["staff"] = json!([{"name":"Тест","user_id":"000101","rooms":["Школа / 101","Школа / 102"],
                           "authored_readings":3,"days_with_submission":2}]);
        r["building_daily"] = json!([{"date":"2026-01-01","building":"А"},{"date":"2026-01-02","building":"А"},
                                    {"date":"2026-01-01","building":"Б"},{"date":"2026-01-02","building":"Б"}]);
        let mut archive = zip::ZipArchive::new(Cursor::new(build_xlsx(&r).unwrap())).unwrap();
        let shared = read_xlsx_file(&mut archive, "xl/sharedStrings.xml");
        let mut sheet = |n| read_xlsx_file(&mut archive, &format!("xl/worksheets/sheet{n}.xml"));
        let summary = sheet(1);
        assert_eq!(text_cell(&shared, &summary, "A8"), "Количество кабинетов");
        assert_eq!(cell_value(&summary, "B8"), Some("2"));
        let day = sheet(2);
        assert_eq!(cell_value(&day, "H2"), Some("1"));
        assert_eq!(cell_value(&day, "I2"), Some("3"));
        let rooms = sheet(3);
        assert_eq!(cell_value(&rooms, "K2"), Some("2"));
        let detail = sheet(4);
        assert_eq!(cell_value(&detail, "H2"), Some("1"));
        assert_eq!(text_cell(&shared, &detail, "I2"), "Да");
        assert_eq!(
            text_cell(&shared, &detail, "J2"),
            "2026-01-03 06:30:00+10:00"
        );
        assert_eq!(text_cell(&shared, &detail, "K2"), "Тест");
        let buildings = sheet(5);
        for (n, date, b) in [
            (2, "2026-01-01", "А"),
            (3, "2026-01-02", "А"),
            (4, "2026-01-01", "Б"),
            (5, "2026-01-02", "Б"),
        ] {
            assert_eq!(text_cell(&shared, &buildings, &format!("A{n}")), date);
            assert_eq!(text_cell(&shared, &buildings, &format!("B{n}")), b);
        }
        let staff = sheet(7);
        assert_eq!(text_cell(&shared, &staff, "B2"), "000101");
        assert_eq!(text_cell(&shared, &staff, "C2"), "Школа / 101; Школа / 102");
        assert_eq!(cell_value(&staff, "I2"), Some("3"));
        assert_eq!(cell_value(&staff, "J2"), Some("2"));
    }

    #[test]
    fn missing_rooms_are_capped_in_pdf_and_complete_in_xlsx() {
        let mut report = sample_report();
        report["summary"]["humidity_average"] = json!(57.5);
        report["summary"]["awaiting"] = json!(3);
        report["staff"] = json!([{"name":format!("Тестович {} Конец","Щ".repeat(50)),"rooms_count":2,"measured_room_days":4,
                                "authored_readings":7,"missing_room_days":1}]);
        report["building_summary"] =
            json!([{"building":"Филиал","coverage":75,"average":21,"missing":1,"out_of_range":0}]);
        assert!(pdf_missing_rows(&report).next().is_none());
        report["missing"] = json!((1..=101)
            .map(|i| json!({
                "date": "2026-01-02",
                "building": "Школа",
                "room": format!("Метка{i:03}"),
                "room_id": i,
            }))
            .collect::<Vec<_>>());
        let selected: Vec<_> = pdf_missing_rows(&report).collect();
        assert_eq!(selected.len(), 100);
        assert_eq!(selected[0]["room_id"], 1);
        assert_eq!(selected[99]["room_id"], 100);

        let mut archive = zip::ZipArchive::new(Cursor::new(build_xlsx(&report).unwrap())).unwrap();
        let workbook = read_xlsx_file(&mut archive, "xl/workbook.xml");
        assert!(workbook.contains("<sheet name=\"Пропуски\" sheetId=\"8\""));
        let shared = read_xlsx_file(&mut archive, "xl/sharedStrings.xml");
        let missing = read_xlsx_file(&mut archive, "xl/worksheets/sheet8.xml");
        assert_eq!(text_cell(&shared, &missing, "D1"), "ID кабинета");
        assert_eq!(text_cell(&shared, &missing, "C2"), "Метка001");
        assert_eq!(text_cell(&shared, &missing, "C102"), "Метка101");
        assert_eq!(cell_value(&missing, "D102"), Some("101"));

        // Where Poppler is installed, also verify the actual rendered text across pages.
        let pdf = build_pdf(&report).unwrap();
        let mut reader = match Command::new("pdftotext")
            .args(["-layout", "-enc", "UTF-8", "-", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(reader) => reader,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => panic!("Failed to start pdftotext: {err}"),
        };
        reader.stdin.take().unwrap().write_all(&pdf).unwrap();
        let output = reader.wait_with_output().unwrap();
        assert!(output.status.success());
        let extracted = String::from_utf8(output.stdout).unwrap();
        let text = extracted.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            text.contains("Пропуски (первые 100; полный список в Excel)"),
            "{text}"
        );
        assert!(text.contains("2026-01-02 Школа Метка001"), "{text}");
        for i in 1..=100 {
            assert_eq!(text.matches(&format!("Метка{i:03}")).count(), 1, "{i}");
        }
        for marker in [
            "Сравнение зданий",
            "Филиал",
            "Сотрудники MAX",
            "Тестович",
            "Конец",
            "Средняя влажность",
            "57.5 %",
            "Ожидают выгрузку",
            "Отдельных измерений вне порогов",
        ] {
            assert!(text.contains(marker), "Missing {marker}: {text}");
        }
        assert_eq!(
            text.matches('Щ').count(),
            50,
            "unbroken staff name truncated"
        );
        assert!(!text.contains("Метка101"));
    }

    #[test]
    fn xlsx_and_pdf_magic_headers() {
        let report = sample_report();
        let xlsx = build_xlsx(&report).unwrap();
        assert!(xlsx.starts_with(b"PK\x03\x04"));
        if find_font_family().is_some() {
            let pdf = build_pdf(&report).unwrap();
            assert!(pdf.starts_with(b"%PDF-"));
        }
    }
}

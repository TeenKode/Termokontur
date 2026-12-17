//! Excel (XLSX) and PDF report exports matching `termokontur/report_exports.py`.
use super::*;
use axum::http::{header, StatusCode};
use genpdf::{elements, style, Alignment, Document, Element};
use rust_xlsxwriter::{Color, Format, FormatAlign, FormatBorder, Workbook};
use serde_json::Value;
use std::path::{Path, PathBuf};

fn report_bool(v: &Value) -> &'static str {
    if v.as_bool() == Some(true) {
        "Да"
    } else {
        "Нет"
    }
}

fn write_opt_f64(
    sheet: &mut rust_xlsxwriter::Worksheet,
    row: u32,
    col: u16,
    val: &Value,
    fmt: &Format,
) -> Result<(), rust_xlsxwriter::XlsxError> {
    if let Some(n) = val.as_f64() {
        sheet.write_number_with_format(row, col, n, fmt)?;
    } else {
        sheet.write_blank(row, col, fmt)?;
    }
    Ok(())
}

fn write_opt_i64(
    sheet: &mut rust_xlsxwriter::Worksheet,
    row: u32,
    col: u16,
    val: &Value,
    fmt: &Format,
) -> Result<(), rust_xlsxwriter::XlsxError> {
    if let Some(n) = val.as_i64() {
        sheet.write_number_with_format(row, col, n as f64, fmt)?;
    } else {
        sheet.write_blank(row, col, fmt)?;
    }
    Ok(())
}

fn write_opt_str(
    sheet: &mut rust_xlsxwriter::Worksheet,
    row: u32,
    col: u16,
    val: &Value,
    fmt: &Format,
) -> Result<(), rust_xlsxwriter::XlsxError> {
    if let Some(s) = val.as_str() {
        sheet.write_string_with_format(row, col, s, fmt)?;
    } else {
        sheet.write_blank(row, col, fmt)?;
    }
    Ok(())
}

fn build_xlsx(report: &Value) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let mut wb = Workbook::new();
    let head_fmt = Format::new()
        .set_bold()
        .set_font_color(Color::White)
        .set_background_color(Color::RGB(0x176F72))
        .set_border_bottom(FormatBorder::Medium)
        .set_border_bottom_color(Color::RGB(0x114C4E))
        .set_align(FormatAlign::VerticalCenter);
    let text_even = Format::new().set_background_color(Color::RGB(0xF0F7F7));
    let text_odd = Format::new();
    let num_even = Format::new()
        .set_num_format("0.00")
        .set_background_color(Color::RGB(0xF0F7F7));
    let num_odd = Format::new().set_num_format("0.00");
    let pct_even = Format::new()
        .set_num_format("0.0\"%\"")
        .set_background_color(Color::RGB(0xF0F7F7));
    let pct_odd = Format::new().set_num_format("0.0\"%\"");
    let int_even = Format::new()
        .set_num_format("0")
        .set_background_color(Color::RGB(0xF0F7F7));
    let int_odd = Format::new().set_num_format("0");

    // 1. Сводка
    {
        let ws = wb.add_worksheet();
        ws.set_name("Сводка")?;
        ws.set_zoom(90);
        let summary = &report["summary"];
        let rows: Vec<(&str, String)> = vec![
            (
                "Период",
                format!(
                    "{} — {}",
                    report["from"].as_str().unwrap_or(""),
                    report["to"].as_str().unwrap_or("")
                ),
            ),
            (
                "Корпус",
                report["building"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Все здания")
                    .to_owned(),
            ),
            (
                "Часовой пояс",
                report["timezone"].as_str().unwrap_or("UTC").to_owned(),
            ),
            (
                "Охват",
                summary["coverage"]
                    .as_f64()
                    .map(|v| format!("{v:.1}%"))
                    .unwrap_or_else(|| "—".into()),
            ),
            (
                "Измерено / ожидалось",
                format!(
                    "{} / {}",
                    summary["rooms_measured"].as_i64().unwrap_or(0),
                    summary["rooms_total"].as_i64().unwrap_or(0)
                ),
            ),
            (
                "Пропуски",
                summary["missing"].as_i64().unwrap_or(0).to_string(),
            ),
            (
                "Ожидают выгрузку",
                summary["awaiting"].as_i64().unwrap_or(0).to_string(),
            ),
            (
                "Средняя температура, °C",
                summary["average"]
                    .as_f64()
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_else(|| "—".into()),
            ),
            (
                "Средняя влажность, %",
                summary["humidity_average"]
                    .as_f64()
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_else(|| "—".into()),
            ),
            (
                "Минимум / максимум, °C",
                match (summary["minimum"].as_f64(), summary["maximum"].as_f64()) {
                    (Some(a), Some(b)) => format!("{a:.2} / {b:.2}"),
                    _ => "—".into(),
                },
            ),
            (
                "Отклонения (дней / замеров)",
                format!(
                    "{} / {}",
                    summary["out_of_range"].as_i64().unwrap_or(0),
                    summary["deviations"].as_i64().unwrap_or(0)
                ),
            ),
            (
                "Примечание",
                report["note"].as_str().unwrap_or("").to_owned(),
            ),
        ];
        ws.write_string_with_format(0, 0, "Показатель", &head_fmt)?;
        ws.write_string_with_format(0, 1, "Значение", &head_fmt)?;
        ws.set_row_height(0, 34)?;
        for (i, (k, v)) in rows.iter().enumerate() {
            let r = (i + 1) as u32;
            let fmt = if i % 2 == 0 { &text_even } else { &text_odd };
            ws.write_string_with_format(r, 0, *k, fmt)?;
            ws.write_string_with_format(r, 1, v, fmt)?;
        }
        ws.set_column_width(0, 32)?;
        ws.set_column_width(1, 64)?;
    }

    let setup_sheet = |ws: &mut rust_xlsxwriter::Worksheet,
                       headers: &[&str],
                       freeze_cols: u16|
     -> Result<(), rust_xlsxwriter::XlsxError> {
        ws.set_zoom(90);
        ws.set_freeze_panes(1, freeze_cols)?;
        ws.set_row_height(0, 34)?;
        for (c, h) in headers.iter().enumerate() {
            ws.write_string_with_format(0, c as u16, *h, &head_fmt)?;
        }
        Ok(())
    };

    // 2. Сдача
    {
        let ws = wb.add_worksheet();
        ws.set_name("Сдача")?;
        let headers = [
            "Дата",
            "План",
            "Сдано",
            "Пропуски",
            "Ожидают",
            "Охват",
            "Средняя °C",
            "Мин °C",
            "Макс °C",
            "Отклонения",
        ];
        setup_sheet(ws, &headers, 1)?;
        if let Some(arr) = report["daily"].as_array() {
            for (i, item) in arr.iter().enumerate() {
                let r = (i + 1) as u32;
                let (tf, nf, pf, inf) = if i % 2 == 0 {
                    (&text_even, &num_even, &pct_even, &int_even)
                } else {
                    (&text_odd, &num_odd, &pct_odd, &int_odd)
                };
                write_opt_str(ws, r, 0, &item["date"], tf)?;
                write_opt_i64(ws, r, 1, &item["rooms_total"], inf)?;
                write_opt_i64(ws, r, 2, &item["rooms_measured"], inf)?;
                write_opt_i64(ws, r, 3, &item["missing"], inf)?;
                write_opt_i64(ws, r, 4, &item["awaiting"], inf)?;
                write_opt_f64(ws, r, 5, &item["coverage"], pf)?;
                write_opt_f64(ws, r, 6, &item["average"], nf)?;
                write_opt_f64(ws, r, 7, &item["minimum"], nf)?;
                write_opt_f64(ws, r, 8, &item["maximum"], nf)?;
                write_opt_i64(ws, r, 9, &item["out_of_range"], inf)?;
            }
            if !arr.is_empty() {
                ws.autofilter(0, 0, arr.len() as u32, (headers.len() - 1) as u16)?;
            }
        }
    }

    // 3. Температура
    {
        let ws = wb.add_worksheet();
        ws.set_name("Температура")?;
        let headers = [
            "Дата",
            "Корпус",
            "Кабинет",
            "Средняя °C",
            "Мин °C",
            "Макс °C",
            "Замеров",
            "План",
            "Отклонение",
            "Источник",
            "Время замера",
            "Средняя влажность, %",
            "Мин. влажность, %",
            "Макс. влажность, %",
            "Замеров влажности",
        ];
        setup_sheet(ws, &headers, 2)?;
        ws.set_column_width(11, 23)?;
        ws.set_column_width(12, 21)?;
        ws.set_column_width(13, 21)?;
        ws.set_column_width(14, 22)?;
        if let Some(arr) = report["room_daily"].as_array() {
            for (i, item) in arr.iter().enumerate() {
                let r = (i + 1) as u32;
                let (tf, nf, inf) = if i.is_multiple_of(2) {
                    (&text_even, &num_even, &int_even)
                } else {
                    (&text_odd, &num_odd, &int_odd)
                };
                write_opt_str(ws, r, 0, &item["date"], tf)?;
                write_opt_str(ws, r, 1, &item["building"], tf)?;
                write_opt_str(ws, r, 2, &item["room"], tf)?;
                write_opt_f64(ws, r, 3, &item["average"], nf)?;
                write_opt_f64(ws, r, 4, &item["minimum"], nf)?;
                write_opt_f64(ws, r, 5, &item["maximum"], nf)?;
                write_opt_i64(ws, r, 6, &item["readings"], inf)?;
                ws.write_string_with_format(r, 7, report_bool(&item["expected"]), tf)?;
                ws.write_string_with_format(r, 8, report_bool(&item["out_of_range"]), tf)?;
                write_opt_str(ws, r, 9, &item["reporter_name"], tf)?;
                write_opt_str(ws, r, 10, &item["measured_at"], tf)?;
                write_opt_f64(ws, r, 11, &item["humidity_average"], nf)?;
                write_opt_f64(ws, r, 12, &item["humidity_minimum"], nf)?;
                write_opt_f64(ws, r, 13, &item["humidity_maximum"], nf)?;
                write_opt_i64(ws, r, 14, &item["humidity_readings"], inf)?;
            }
            if !arr.is_empty() {
                ws.autofilter(0, 0, arr.len() as u32, (headers.len() - 1) as u16)?;
            }
        }
    }

    // 4. По кабинетам
    {
        let ws = wb.add_worksheet();
        ws.set_name("По кабинетам")?;
        let headers = [
            "Корпус",
            "Кабинет",
            "Ожидалось дней",
            "Сдано дней",
            "Пропусков",
            "Охват",
            "Средняя °C",
            "Мин °C",
            "Макс °C",
            "Дней вне нормы",
        ];
        setup_sheet(ws, &headers, 2)?;
        if let Some(arr) = report["rooms"].as_array() {
            for (i, item) in arr.iter().enumerate() {
                let r = (i + 1) as u32;
                let (tf, nf, pf, inf) = if i % 2 == 0 {
                    (&text_even, &num_even, &pct_even, &int_even)
                } else {
                    (&text_odd, &num_odd, &pct_odd, &int_odd)
                };
                write_opt_str(ws, r, 0, &item["building"], tf)?;
                write_opt_str(ws, r, 1, &item["room"], tf)?;
                write_opt_i64(ws, r, 2, &item["days_total"], inf)?;
                write_opt_i64(ws, r, 3, &item["days_measured"], inf)?;
                write_opt_i64(ws, r, 4, &item["days_missing"], inf)?;
                write_opt_f64(ws, r, 5, &item["coverage"], pf)?;
                write_opt_f64(ws, r, 6, &item["average"], nf)?;
                write_opt_f64(ws, r, 7, &item["minimum"], nf)?;
                write_opt_f64(ws, r, 8, &item["maximum"], nf)?;
                write_opt_i64(ws, r, 9, &item["out_of_range_days"], inf)?;
            }
            if !arr.is_empty() {
                ws.autofilter(0, 0, arr.len() as u32, (headers.len() - 1) as u16)?;
            }
        }
    }

    // 5. Здания
    {
        let ws = wb.add_worksheet();
        ws.set_name("Здания")?;
        let headers = [
            "Корпус",
            "Кабинетов",
            "Средняя °C",
            "Охват",
            "Пропусков",
            "Ожидают",
            "Вне нормы",
        ];
        setup_sheet(ws, &headers, 1)?;
        if let Some(arr) = report["building_summary"].as_array() {
            for (i, item) in arr.iter().enumerate() {
                let r = (i + 1) as u32;
                let (tf, nf, pf, inf) = if i % 2 == 0 {
                    (&text_even, &num_even, &pct_even, &int_even)
                } else {
                    (&text_odd, &num_odd, &pct_odd, &int_odd)
                };
                write_opt_str(ws, r, 0, &item["building"], tf)?;
                write_opt_i64(ws, r, 1, &item["rooms"], inf)?;
                write_opt_f64(ws, r, 2, &item["average"], nf)?;
                write_opt_f64(ws, r, 3, &item["coverage"], pf)?;
                write_opt_i64(ws, r, 4, &item["missing"], inf)?;
                write_opt_i64(ws, r, 5, &item["awaiting"], inf)?;
                write_opt_i64(ws, r, 6, &item["out_of_range"], inf)?;
            }
            if !arr.is_empty() {
                ws.autofilter(0, 0, arr.len() as u32, (headers.len() - 1) as u16)?;
            }
        }
    }

    // 6. Влажность
    {
        let ws = wb.add_worksheet();
        ws.set_name("Влажность")?;
        let headers = [
            "Дата",
            "Здание",
            "Средняя влажность, %",
            "Минимум, %",
            "Максимум, %",
            "Кабинетов с данными",
            "Замеров",
        ];
        setup_sheet(ws, &headers, 2)?;
        for (col, width) in [15, 25, 23, 16, 16, 24, 15].into_iter().enumerate() {
            ws.set_column_width(col as u16, width)?;
        }
        if let Some(arr) = report["building_daily"].as_array() {
            for (i, item) in arr.iter().enumerate() {
                let r = (i + 1) as u32;
                let (tf, nf, inf) = if i.is_multiple_of(2) {
                    (&text_even, &num_even, &int_even)
                } else {
                    (&text_odd, &num_odd, &int_odd)
                };
                write_opt_str(ws, r, 0, &item["date"], tf)?;
                write_opt_str(ws, r, 1, &item["building"], tf)?;
                write_opt_f64(ws, r, 2, &item["humidity_average"], nf)?;
                write_opt_f64(ws, r, 3, &item["humidity_minimum"], nf)?;
                write_opt_f64(ws, r, 4, &item["humidity_maximum"], nf)?;
                write_opt_i64(ws, r, 5, &item["humidity_rooms"], inf)?;
                write_opt_i64(ws, r, 6, &item["humidity_readings"], inf)?;
            }
            if !arr.is_empty() {
                ws.autofilter(0, 0, arr.len() as u32, (headers.len() - 1) as u16)?;
            }
        }
    }

    // 7. Сотрудники
    {
        let ws = wb.add_worksheet();
        ws.set_name("Сотрудники")?;
        let headers = [
            "Сотрудник",
            "Кабинетов",
            "Назначено дней",
            "Сдано",
            "Пропусков",
            "Охват",
            "Передано замеров",
        ];
        setup_sheet(ws, &headers, 1)?;
        if let Some(arr) = report["staff"].as_array() {
            for (i, item) in arr.iter().enumerate() {
                let r = (i + 1) as u32;
                let (tf, pf, inf) = if i % 2 == 0 {
                    (&text_even, &pct_even, &int_even)
                } else {
                    (&text_odd, &pct_odd, &int_odd)
                };
                write_opt_str(ws, r, 0, &item["name"], tf)?;
                write_opt_i64(ws, r, 1, &item["rooms_count"], inf)?;
                write_opt_i64(ws, r, 2, &item["assigned_room_days"], inf)?;
                write_opt_i64(ws, r, 3, &item["measured_room_days"], inf)?;
                write_opt_i64(ws, r, 4, &item["missing_room_days"], inf)?;
                write_opt_f64(ws, r, 5, &item["coverage"], pf)?;
                write_opt_i64(ws, r, 6, &item["authored_readings"], inf)?;
            }
            if !arr.is_empty() {
                ws.autofilter(0, 0, arr.len() as u32, (headers.len() - 1) as u16)?;
            }
        }
    }

    // 8. Пропуски
    {
        let ws = wb.add_worksheet();
        ws.set_name("Пропуски")?;
        let headers = ["Дата", "Здание", "Кабинет", "ID кабинета"];
        setup_sheet(ws, &headers, 1)?;
        for (col, width) in [15, 30, 30, 17].into_iter().enumerate() {
            ws.set_column_width(col as u16, width)?;
        }
        if let Some(arr) = report["missing"].as_array() {
            for (i, item) in arr.iter().enumerate() {
                let r = (i + 1) as u32;
                let (tf, inf) = if i.is_multiple_of(2) {
                    (&text_even, &int_even)
                } else {
                    (&text_odd, &int_odd)
                };
                write_opt_str(ws, r, 0, &item["date"], tf)?;
                write_opt_str(ws, r, 1, &item["building"], tf)?;
                write_opt_str(ws, r, 2, &item["room"], tf)?;
                write_opt_i64(ws, r, 3, &item["room_id"], inf)?;
            }
            if !arr.is_empty() {
                ws.autofilter(0, 0, arr.len() as u32, (headers.len() - 1) as u16)?;
            }
        }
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

fn build_pdf(report: &Value) -> Result<Vec<u8>, Response> {
    let Some(family) = find_font_family() else {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Не найдены шрифты для формирования PDF",
        ));
    };
    let mut doc = Document::new(family);
    doc.set_title("Термоконтур · Отчёт");
    doc.set_paper_size(genpdf::Size::new(210, 297));
    let mut decorator = genpdf::SimplePageDecorator::new();
    decorator.set_margins(12);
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
        building,
        report["timezone"].as_str().unwrap_or("UTC"),
    )));
    doc.push(elements::Break::new(0.5));

    let s = &report["summary"];
    doc.push(elements::Paragraph::new(format!(
        "Охват: {} · Измерено: {}/{} · Пропусков: {} · Отклонений: {}",
        s["coverage"]
            .as_f64()
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "—".into()),
        s["rooms_measured"].as_i64().unwrap_or(0),
        s["rooms_total"].as_i64().unwrap_or(0),
        s["missing"].as_i64().unwrap_or(0),
        s["out_of_range"].as_i64().unwrap_or(0),
    )));
    if let Some(avg) = s["average"].as_f64() {
        doc.push(elements::Paragraph::new(format!(
            "Средняя температура: {avg:.2} °C"
        )));
    }
    doc.push(elements::Break::new(0.5));

    if let Some(rooms) = report["rooms"].as_array() {
        let mut table = elements::TableLayout::new(vec![2, 2, 1, 1, 1, 1]);
        table.set_cell_decorator(elements::FrameCellDecorator::new(true, true, false));
        let _ = table
            .row()
            .element(elements::Paragraph::new("Корпус").styled(style::Style::new().bold()))
            .element(elements::Paragraph::new("Кабинет").styled(style::Style::new().bold()))
            .element(elements::Paragraph::new("План").styled(style::Style::new().bold()))
            .element(elements::Paragraph::new("Сдано").styled(style::Style::new().bold()))
            .element(elements::Paragraph::new("Охват").styled(style::Style::new().bold()))
            .element(elements::Paragraph::new("Средняя").styled(style::Style::new().bold()))
            .push();
        for item in rooms {
            let cov = item["coverage"]
                .as_f64()
                .map(|v| format!("{v:.1}%"))
                .unwrap_or_else(|| "—".into());
            let avg = item["average"]
                .as_f64()
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "—".into());
            let _ = table
                .row()
                .element(elements::Paragraph::new(
                    item["building"].as_str().unwrap_or(""),
                ))
                .element(elements::Paragraph::new(
                    item["room"].as_str().unwrap_or(""),
                ))
                .element(elements::Paragraph::new(
                    item["days_total"].as_i64().unwrap_or(0).to_string(),
                ))
                .element(elements::Paragraph::new(
                    item["days_measured"].as_i64().unwrap_or(0).to_string(),
                ))
                .element(elements::Paragraph::new(cov))
                .element(elements::Paragraph::new(avg))
                .push();
        }
        doc.push(table);
    }

    let mut missing = pdf_missing_rows(report).peekable();
    if missing.peek().is_some() {
        doc.push(elements::Break::new(0.5));
        doc.push(
            elements::Paragraph::new(format!(
                "Пропуски (первые {PDF_MISSING_LIMIT}; полный список в Excel)"
            ))
            .styled(style::Style::new().bold()),
        );
        let mut table = elements::TableLayout::new(vec![2, 3, 3]);
        table.set_cell_decorator(elements::FrameCellDecorator::new(true, true, false));
        let mut header = table.row();
        for title in ["Дата", "Здание", "Кабинет"] {
            header.push_element(elements::Paragraph::new(title).styled(style::Style::new().bold()));
        }
        header.push().map_err(|_| pdf_generation_error())?;
        for item in missing {
            table
                .row()
                .element(elements::Paragraph::new(
                    item["date"].as_str().unwrap_or(""),
                ))
                .element(elements::Paragraph::new(
                    item["building"].as_str().unwrap_or(""),
                ))
                .element(elements::Paragraph::new(
                    item["room"].as_str().unwrap_or(""),
                ))
                .push()
                .map_err(|_| pdf_generation_error())?;
        }
        doc.push(table);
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
        assert_eq!(text_cell(&shared, &overview, "A10"), "Средняя влажность, %");
        assert_eq!(text_cell(&shared, &overview, "B10"), "45.25");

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

        let rooms = read_xlsx_file(&mut archive, "xl/worksheets/sheet3.xml");
        assert_eq!(text_cell(&shared, &rooms, "C2"), "101");
        assert_eq!(cell_value(&rooms, "L2"), Some("40.5"));
        assert_eq!(cell_value(&rooms, "O2"), Some("4"));
        assert_eq!(text_cell(&shared, &rooms, "C3"), "102");
        assert_eq!(cell_value(&rooms, "L3"), Some("50"));
    }

    #[test]
    fn missing_rooms_are_capped_in_pdf_and_complete_in_xlsx() {
        let mut report = sample_report();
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
            .args(["-enc", "UTF-8", "-", "-"])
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

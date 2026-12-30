use super::archive::{MAX_ZIP_ENTRIES, attributes, capped_zip, zip_entry};
use super::epub::{MAX_EPUB_PARTS, epub_spine, read_epub};
use super::office::slide_names;
use super::*;
use std::io::Write;

/// A `stat` taken before the open cannot see a FIFO renamed into place since.
#[test]
fn readers_pass_over_fifo() {
    let dir = temporary_extract_dir("fifo");
    for name in [
        "a.txt", "a.html", "a.docx", "a.epub", "a.eml", "a.rtf", "a.doc",
    ] {
        let path = dir.join(name);
        crate::test_env::make_fifo(&path);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(content(&path));
        });
        let text = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("{name}: the reader waits on the FIFO"));
        assert_eq!(text, None, "{name}");
    }
}

#[test]
fn pages_and_markdown_name_titles() {
    assert_eq!(
        decode_entities("A &amp; B &#8212; C &#x2014; D &nbsp;&bogus; &".to_owned()),
        "A & B — C — D  &bogus; &"
    );
    let html = "<html><head><title>Shader Setup &#8212; Nsight</title><style>p{}</style></head>\
                    <body><H1>Shader <b>Setup</b></h1><p>Use the &lt;debugger&gt;.</p><script>x<y</script></body></html>";
    assert_eq!(
        html_element(html, "title").as_deref(),
        Some("Shader Setup — Nsight")
    );
    assert_eq!(html_element(html, "h1").as_deref(), Some("Shader Setup"));
    assert_eq!(
        html_element("<title>The <style> element</title>", "title").as_deref(),
        Some("The <style> element")
    );
    let text = html_text(html);
    assert!(text.contains("Use the <debugger>.") && !text.contains("p{}") && !text.contains("x<y"));
    assert_eq!(
        markdown_headings("intro\n## Usage\n# Getting started #\n#hashtag\n# Second"),
        ["Getting started", "Second", "Usage"]
    );
}

#[test]
fn html_page_indexed_as_text() {
    let dir = temporary_extract_dir("html");
    let path = dir.join("page.html");
    std::fs::write(
        &path,
        r#"<html><head><title>Ata</title><style>.destaque{}</style></head><body><h1>Reuni&#227;o</h1><p class="destaque">Relat&#243;rio</p><table><tr><td>cela</td><td>celb</td></tr></table><p>caf&eacute; <b>for</b>te</p><img src="x.png" alt="diagrama de fluxo"><a href="https://example.org/endereco" title='Página inicial'>link</a><script>var contador</script></body></html>"#,
    )
    .unwrap();
    let text = content(&path).unwrap();
    for word in [
        "Relatório",
        "cela",
        "celb",
        "café",
        "forte",
        "diagrama",
        "inicial",
    ] {
        assert!(
            text.split_whitespace().any(|w| w == word),
            "{word} in {text:?}"
        );
    }
    for markup in ["destaque", "contador", "class", "<p", "endereco", "x.png"] {
        assert!(!text.contains(markup), "{markup} in {text:?}");
    }
    let page = described(&path).unwrap();
    assert_eq!(page.declared_title.as_deref(), Some("Ata"));
    assert_eq!(page.prominent, ["Reunião"]);
    assert!(page.text.contains("Relatório"));
}

/// Expected values from the HTML standard: tag open state, comments and the numeric
/// character reference table.
#[test]
fn html_comments_dropped_text_kept() {
    for (html, text) in [
        ("if a < b then <b>c</b>", "if a < b then c"),
        ("1<2", "1<2"),
        ("end <", "end <"),
        ("x<!-- old <p>secret</p> text -->y", "xy"),
        ("x<!-->y", "xy"),
        ("x<!--->y", "xy"),
        ("x<!-- never closed <p>y</p>", "x"),
        ("don&#146;t &#x80;5 &#129;", "don\u{2019}t \u{20ac}5 \u{81}"),
        ("a<!-- x --!>b", "ab"),
        (
            "<title>Using <!-- in HTML</title><p>body<!-- note -->",
            "\nUsing <!-- in HTML\n\nbody",
        ),
        ("<textarea><!--</textarea>c", " <!-- c"),
        (
            "<title>The <style> element</title><p>body",
            "\nThe <style> element\n\nbody",
        ),
        ("<title>never closed<p>a<title>b", "\nnever closed\na\nb"),
        ("<title>a</title-x> b</TITLE >c", "\na</title-x> b\nc"),
        ("<title-bar><script>x</script>a</title-bar>b", "\n a\nb"),
        ("<styled-box>a</styled-box>b", " a b"),
        ("<title/>a<!-- note -->b", "\nab"),
        (
            "&#0;&#xD800;&#x110000;&#99999999999;",
            "\u{fffd}\u{fffd}\u{fffd}\u{fffd}",
        ),
        ("&#+65; &#x; &#;", "&#+65; &#x; &#;"),
        ("caf&#233 &#xE9t&#233", "café \u{e9}t\u{e9}"),
        ("don&#146t &#x41g &#65&#66;", "don\u{2019}t Ag AB"),
        (
            "&# 65 &#x &eacute &#99999999999 b",
            "&# 65 &#x &eacute \u{fffd} b",
        ),
        ("&#159;&#160;&#127;", "\u{178}\u{a0}\u{7f}"),
    ] {
        assert_eq!(html_text(html), text, "{html}");
    }
}

#[test]
fn unclosed_script_hides_the_rest() {
    assert_eq!(html_text("<p>kept<script>a<script>b<style>c"), "\nkept");
}

#[test]
fn office_lines_keep_whole_words() {
    let docx = br#"<w:document><w:body><w:p><w:r><w:instrText> XE "index" </w:instrText></w:r><w:r><w:t>Re</w:t></w:r><w:r><w:delText>xx</w:delText></w:r><w:r><w:t>lat&#243;rio</w:t></w:r></w:p><w:p><w:r><w:t xml:space="preserve">Lopes &amp; Filhos</w:t></w:r><w:r><w:br/></w:r><w:r><w:t>Curitiba</w:t></w:r></w:p></w:body></w:document>"#;
    let mut out = String::new();
    xml_text_lines(docx, &mut out);
    assert_eq!(out, "Relatório\nLopes & Filhos\nCuritiba\n");

    let odt = br#"<office:text><text:h>Ata da reuni&#227;o<office:annotation><text:p>nota</text:p></office:annotation></text:h><text:p>Pauta<text:tab/>1<text:s/>item</text:p></office:text>"#;
    let mut out = String::new();
    xml_text_lines(odt, &mut out);
    assert_eq!(out, "Ata da reunião\nPauta\t1 item\n");
}

fn temporary_extract_dir(label: &str) -> crate::test_env::ScratchDir {
    crate::test_env::scratch_dir(&format!("lsearch-ex-{label}"))
}

fn stored_zip_options() -> zip::write::SimpleFileOptions {
    zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)
}

#[test]
fn text_file_and_binary_reject() {
    let dir = temporary_extract_dir("txt");
    let txt = dir.join("note.txt");
    std::fs::write(&txt, b"hello brave world").unwrap();
    assert!(content(&txt).unwrap().contains("brave"));

    let bin = dir.join("blob.txt");
    std::fs::write(&bin, [0u8, 1, 2, 3, 0, 9]).unwrap();
    assert!(content(&bin).is_none());

    let unknown = dir.join("thing.xyz");
    std::fs::write(&unknown, b"data").unwrap();
    assert!(content(&unknown).is_none());
}

/// The bytes are those Python's codecs write for each text.
#[test]
fn old_encodings_of_plain_text() {
    let dir = temporary_extract_dir("encodings");
    let read = |bytes: &[u8]| {
        let path = dir.join("note.txt");
        std::fs::write(&path, bytes).unwrap();
        content(&path).unwrap()
    };
    for (bytes, text) in [
        (&b"Relat\xf3rio de gest\xe3o"[..], "Relatório de gestão"),
        (b"Le chef-d'\x9cuvre \x96 10 \x80", "Le chef-d'œuvre – 10 €"),
        (b"\xff\xfeA\0\xe7\0\xe3\0o\0", "Ação"),
        (b"\xfe\xff\0A\0\xe7\0\xe3\0o", "Ação"),
        // An accented capital and the quote after it are also one UTF-8 character.
        (b"\x93JOS\xc9\x94 e \xabCAF\xc9\xbb", "“JOSÉ” e «CAFÉ»"),
        (b"\x97\x97\x97\x97\x97\x97 n\xe3o", "—————— não"),
        // One byte cut off leaves the rest of a UTF-8 text as it is.
        (
            b"Jos\xc3\xa9 Ant\xc3\xb4nio gest\xc3",
            "José Antônio gest\u{fffd}",
        ),
    ] {
        assert_eq!(read(bytes), text);
    }
    // "Привет, мир" in Windows-1251 and KOI8-R, under more markup than text.
    for greeting in [
        &b"\xcf\xf0\xe8\xe2\xe5\xf2, \xec\xe8\xf0"[..],
        b"\xf0\xd2\xc9\xd7\xc5\xd4, \xcd\xc9\xd2",
    ] {
        let page = [b"<p class=\"greeting\">".as_slice(), greeting, b"</p>"].concat();
        let text = read(&page);
        assert!(text.contains("greeting"), "{text}");
        assert!(!text.contains(|c: char| c.is_alphabetic() && !c.is_ascii()));
    }
}

/// A document of each kind that says "zebra" and takes a little over 1 MiB, with the
/// setting that caps its size.
fn documents_over_one_mebibyte() -> [(&'static str, Vec<u8>, &'static str); 8] {
    let padding = " ".repeat(1 << 20);
    let zipped = |mut parts: Vec<(String, String)>| {
        parts.push(("padding".to_owned(), padding.clone()));
        office_zip(&parts).into_inner()
    };
    let word = [
        [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1].as_slice(),
        padding.as_bytes(),
    ]
    .concat();
    let docx = zipped(vec![(
        "word/document.xml".to_owned(),
        "<w:document><w:p><w:t>zebra</w:t></w:p></w:document>".to_owned(),
    )]);
    let epub = zipped(book(&["<p>zebra</p>"]));
    let html = format!("<p>zebra</p>{padding}").into_bytes();
    let mail = format!("Subject: a\n\nzebra{padding}").into_bytes();
    let rtf = format!("{{\\rtf1 zebra{padding}}}").into_bytes();
    let (text, office) = ("BIG_SEARCH_TEXT_MAX_MB", "BIG_SEARCH_OFFICE_MAX_MB");
    [
        ("a.txt", format!("zebra{padding}").into_bytes(), text),
        ("a.html", html, text),
        ("a.eml", mail, text),
        ("a.rtf", rtf, text),
        ("a.docx", docx, office),
        ("a.epub", epub, office),
        ("a.doc", word, office),
        (
            "a.pdf",
            format!("%PDF-1.4{padding}").into_bytes(),
            "BIG_SEARCH_PDF_MAX_MB",
        ),
    ]
}

#[test]
fn documents_over_input_cap_refused() {
    let _programs = crate::test_env::fake_programs(&[
        ("antiword", "#!/bin/sh\necho zebra\n"),
        ("pdftotext", "#!/bin/sh\necho zebra\n"),
    ]);
    let dir = temporary_extract_dir("input-cap");
    for (name, bytes, setting) in documents_over_one_mebibyte() {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        let read_with_cap = |megabytes| {
            let _cap = crate::test_env::EnvVarGuard::set(setting, megabytes);
            content(&path)
        };
        let read = read_with_cap("2").unwrap_or_default();
        assert!(read.contains("zebra"), "{name} within the cap: {read:.80}");
        assert_eq!(read_with_cap("1"), None, "{name} over the cap");
    }
}

fn office_zip(parts: &[(impl AsRef<str>, impl AsRef<[u8]>)]) -> std::io::Cursor<Vec<u8>> {
    let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in parts {
        zw.start_file(name.as_ref(), stored_zip_options()).unwrap();
        zw.write_all(body.as_ref()).unwrap();
    }
    let mut zip = zw.finish().unwrap();
    zip.set_position(0);
    zip
}

/// Declares every entry of `size` bytes as a deflate stream that inflates to nothing
/// (the header fields of APPNOTE 4.3.7 and 4.3.12).
fn declared_deflate(zip: std::io::Cursor<Vec<u8>>, size: u32) -> std::io::Cursor<Vec<u8>> {
    let mut bytes = zip.into_inner();
    for (signature, method_at) in [(b"PK\x03\x04", 8), (b"PK\x01\x02", 10)] {
        let headers: Vec<usize> = memchr::memmem::find_iter(&bytes, signature).collect();
        for header in headers {
            let method = header + method_at;
            let sizes = method + 10;
            if bytes[sizes..sizes + 4] == size.to_le_bytes() {
                bytes[method] = 8;
                bytes[method + 6..method + 10].fill(0);
                bytes[sizes + 4..sizes + 8].fill(0);
            }
        }
    }
    std::io::Cursor::new(bytes)
}

/// Expected text per ECMA-376: the runs of a paragraph are one text, deleted text and
/// field codes are left out, each `si` is one shared string and `rPh` only its phonetic
/// reading.
#[test]
fn office_index_text_as_written() {
    let docx = r#"<w:document><w:body><w:p><w:r><w:instrText> HYPERLINK "x" </w:instrText></w:r><w:r><w:t>Re</w:t></w:r><w:r><w:delText>xx</w:delText></w:r><w:r><w:t>lat&#243;rio</w:t></w:r></w:p></w:body></w:document>"#;
    let xlsx = r#"<sst><si><t>Alfa</t></si><si><r><t>Be</t></r><r><t>ta</t></r></si><si><t>漢字</t><rPh sb="0" eb="2"><t>カンジ</t></rPh></si></sst>"#;
    let pptx = r#"<p:sld><a:p><a:r><a:t>Re</a:t></a:r><a:r><a:t>latório</a:t></a:r></a:p></p:sld>"#;
    // Writers choose the prefix; the .NET Open XML SDK writes `x:`.
    let xlsx_prefixed =
        r#"<x:sst><x:si><x:t>Fornecedor</x:t></x:si><x:si><x:t>Valor</x:t></x:si></x:sst>"#;
    let pptx_break = r#"<p:sld><a:p><a:r><a:t>Primeira</a:t></a:r><a:br/><a:r><a:t>Segunda</a:t></a:r></a:p></p:sld>"#;
    let odt_note = r#"<office:text><text:p>palavra<text:note><text:note-citation>1</text:note-citation><text:note-body><text:p>rodape</text:p></text:note-body></text:note> segue</text:p></office:text>"#;
    let docx_nested = r#"<w:document><w:body><w:p><w:r><w:t>antes</w:t></w:r><w:r><w:pict><v:textbox><w:txbxContent><w:p><w:r><w:t>caixa</w:t></w:r></w:p></w:txbxContent></v:textbox></w:pict></w:r><w:r><w:t>depois</w:t></w:r><w:r><w:br></w:br><w:t xml:space="preserve">linha </w:t></w:r><w:r><w:t>ref</w:t><w:noBreakHyphen/><w:t>hifen</w:t></w:r></w:p></w:body></w:document>"#;
    for (ext, part, xml, expected) in [
        ("docx", "word/document.xml", docx, "Relatório\n"),
        ("xlsx", "xl/sharedStrings.xml", xlsx, "Alfa\nBeta\n漢字\n"),
        ("pptx", "ppt/slides/slide1.xml", pptx, "Relatório\n"),
        (
            "xlsx",
            "xl/sharedStrings.xml",
            xlsx_prefixed,
            "Fornecedor\nValor\n",
        ),
        (
            "pptx",
            "ppt/slides/slide1.xml",
            pptx_break,
            "Primeira\nSegunda\n",
        ),
        (
            "odt",
            "content.xml",
            odt_note,
            "palavra 1\nrodape\n segue\n",
        ),
        (
            "docx",
            "word/document.xml",
            docx_nested,
            "antes caixa\ndepois\nlinha ref-hifen\n",
        ),
    ] {
        let text = office_text_from_reader(office_zip(&[(part, xml)]), ext);
        assert_eq!(text.as_deref(), Some(expected), "{ext}");
    }
}

/// ECMA-376 18.3.1.4: `t` is the cell's type. `s` indexes the shared table, `n`, `b`
/// and `e` hold no text; `inlineStr` and a formula's `str` do.
#[test]
fn xlsx_sheet_strings_indexed() {
    let sheet = r#"<x:worksheet><x:sheetData>
        <x:row><x:c t="inlineStr"><x:is><x:r><x:t>Re</x:t></x:r><x:r><x:t>lat&#243;rio</x:t></x:r><x:rPh><x:t>xx</x:t></x:rPh></x:is></x:c><x:c t="s"><x:v>0</x:v></x:c><x:c><x:v>45000</x:v></x:c><x:c t="str"><x:f>A1&amp;"!"</x:f><x:v>Total geral</x:v></x:c></x:row>
        <x:row><x:c t="b"><x:v>1</x:v></x:c><x:c t="e"><x:v>#REF!</x:v></x:c><x:c t="inlineStr"><x:is><x:t>Fim</x:t></x:is></x:c></x:row>
    </x:sheetData></x:worksheet>"#;
    let text = office_text_from_reader(office_zip(&[("xl/worksheets/sheet1.xml", sheet)]), "xlsx");
    assert_eq!(text.as_deref(), Some("Relatório\tTotal geral\nFim\n"));
}

#[test]
fn office_text_outside_body_indexed() {
    let docx = [
        (
            "word/footnotes.xml",
            "<w:footnotes><w:p><w:t>Nota</w:t></w:p></w:footnotes>",
        ),
        (
            "word/footer1.xml",
            "<w:ftr><w:p><w:t>Rodapé</w:t></w:p></w:ftr>",
        ),
        (
            "word/document.xml",
            "<w:document><w:p><w:t>Corpo</w:t></w:p></w:document>",
        ),
        (
            "word/header1.xml",
            "<w:hdr><w:p><w:t>Cabeçalho</w:t></w:p></w:hdr>",
        ),
    ];
    let text = office_text_from_reader(office_zip(&docx), "docx");
    assert_eq!(text.as_deref(), Some("Corpo\nCabeçalho\nRodapé\nNota\n"));

    let pptx = [
        (
            "ppt/notesSlides/notesSlide1.xml",
            "<p:notes><a:p><a:t>Fala</a:t></a:p></p:notes>",
        ),
        (
            "ppt/slides/slide1.xml",
            "<p:sld><a:p><a:t>Slide</a:t></a:p></p:sld>",
        ),
    ];
    let text = office_text_from_reader(office_zip(&pptx), "pptx");
    assert_eq!(text.as_deref(), Some("Slide\nFala\n"));
}

#[test]
fn zip_entry_cap_refuses_one_more() {
    let docx = |entries: usize| {
        let mut parts = vec![(
            "word/document.xml".to_string(),
            "<w:p><w:t>dentro</w:t></w:p>",
        )];
        parts.extend((1..entries).map(|n| (format!("pad/{n}"), "")));
        let parts: Vec<(&str, &str)> = parts.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        office_text_from_reader(office_zip(&parts), "docx")
    };
    assert_eq!(docx(MAX_ZIP_ENTRIES).as_deref(), Some("dentro\n"));
    assert_eq!(docx(MAX_ZIP_ENTRIES + 1), None);
}

#[test]
fn archive_markup_budget_stops_reading() {
    let _lock = crate::test_env::env_lock();
    let _cap = crate::test_env::EnvVarGuard::set("BIG_SEARCH_EXTRACT_MAX_MB", "1");
    let empty_rows = format!("<worksheet>{}</worksheet>", "<row/>".repeat(1 << 18));
    let last = r#"<worksheet><row><c t="inlineStr"><is><t>fim</t></is></c></row></worksheet>"#;
    let names: Vec<String> = (1..=6)
        .map(|n| format!("xl/worksheets/sheet{n}.xml"))
        .collect();
    let mut parts: Vec<(&str, &str)> = names[..5]
        .iter()
        .map(|n| (n.as_str(), empty_rows.as_str()))
        .collect();
    parts.push((names[5].as_str(), last));
    assert_eq!(
        office_text_from_reader(office_zip(&parts[4..]), "xlsx").as_deref(),
        Some("fim\n")
    );
    assert_eq!(office_text_from_reader(office_zip(&parts), "xlsx"), None);

    // Empty stored blocks, then an empty final one (RFC 1951): a part that yields
    // nothing costs the budget its compressed size.
    let mut nothing = [0, 0, 0, 0xff, 0xff].repeat((1 << 20) / 5);
    nothing.extend_from_slice(&[3, 0]);
    let size = u32::try_from(nothing.len()).unwrap();
    let mut parts: Vec<(&str, &[u8])> = names[..5]
        .iter()
        .map(|n| (n.as_str(), nothing.as_slice()))
        .collect();
    parts.push((names[5].as_str(), last.as_bytes()));
    let read = |parts| office_text_from_reader(declared_deflate(office_zip(parts), size), "xlsx");
    assert_eq!(read(&parts[4..]).as_deref(), Some("fim\n"));
    assert_eq!(read(&parts), None);
}

#[test]
fn docx_zip_xml_extraction() {
    let dir = temporary_extract_dir("docx");
    let path = dir.join("doc.docx");
    {
        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        zw.start_file("word/document.xml", stored_zip_options())
            .unwrap();
        zw.write_all(
            br#"<?xml version="1.0"?><w:document><w:body><w:p><w:r>
                    <w:t>quarterly budget review</w:t></w:r></w:p></w:body></w:document>"#,
        )
        .unwrap();
        zw.finish().unwrap();
    }
    assert!(is_content_path(&path));
    let text = content(&path).unwrap();
    assert!(text.contains("quarterly"));
    assert!(text.contains("budget"));
}

fn book(chapters: &[&str]) -> Vec<(String, String)> {
    let container = r#"<container><rootfile full-path="book.opf"/></container>"#;
    let items: String = (0..chapters.len())
        .map(|n| format!(r#"<item id="c{n}" href="c{n}.xhtml"/>"#))
        .collect();
    let spine: String = (0..chapters.len())
        .map(|n| format!(r#"<itemref idref="c{n}"/>"#))
        .collect();
    let package = format!("<package><manifest>{items}</manifest><spine>{spine}</spine></package>");
    let mut parts = vec![
        ("META-INF/container.xml".to_owned(), container.to_owned()),
        ("book.opf".to_owned(), package),
    ];
    for (n, chapter) in chapters.iter().enumerate() {
        parts.push((format!("c{n}.xhtml"), (*chapter).to_owned()));
    }
    parts
}

#[test]
fn epub_markup_budget_stops_reading() {
    let _lock = crate::test_env::env_lock();
    let _cap = crate::test_env::EnvVarGuard::set("BIG_SEARCH_EXTRACT_MAX_MB", "1");
    let dir = temporary_extract_dir("epub-budget");
    let path = dir.join("a.epub");
    let markup = "<b></b> ".repeat((1 << 20) / 8);
    let read = |empty_chapters| {
        let mut chapters = vec![markup.as_str(); empty_chapters];
        chapters.push("<p>fim</p>");
        std::fs::write(&path, office_zip(&book(&chapters)).into_inner()).unwrap();
        content(&path)
    };
    assert_eq!(read(3).as_deref().map(str::trim), Some("fim"));
    assert_eq!(read(4), None);
}

#[test]
fn epub_reads_spine_in_order() {
    let dir = temporary_extract_dir("epub");
    let path = dir.join("livro.epub");
    {
        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let mut add = |name: &str, body: &str| {
            zw.start_file(name, stored_zip_options()).unwrap();
            zw.write_all(body.as_bytes()).unwrap();
        };
        add("mimetype", "application/epub+zip");
        add(
            "META-INF/container.xml",
            r#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#,
        );
        add(
            "OEBPS/content.opf",
            r#"<package><metadata><dc:title>Dom Casmurro &amp; Cia</dc:title></metadata>
                <manifest><opf:item id="c2" href="cap%202.xhtml"/><item id="c1" href="cap1.xhtml"/></manifest>
                <spine><itemref idref="c1"/><itemref idref="c2"/><itemref idref="c1"/></spine></package>"#,
        );
        add(
            "OEBPS/cap1.xhtml",
            "<html><body><h1>Do título</h1><p>Uma noite destas&#8230;</p></body></html>",
        );
        add(
            "OEBPS/cap 2.xhtml",
            "<html><body><p>Do livro</p></body></html>",
        );
        zw.finish().unwrap();
    }
    assert!(is_content_path(&path));
    let (text, title) = read_epub(&path).unwrap();
    assert_eq!(title.as_deref(), Some("Dom Casmurro & Cia"));
    assert_eq!(text.matches("Do título").count(), 1, "{text:?}");
    let (first, second) = (
        text.find("Do título").unwrap(),
        text.find("Do livro").unwrap(),
    );
    assert!(
        first < second && text.contains("Uma noite destas…"),
        "{text:?}"
    );
}

#[test]
fn bare_name_read_by_its_bytes() {
    let dir = temporary_extract_dir("bare");
    for (name, bytes, text) in [
        ("LEIAME", b"segredo\n".as_slice(), Some("segredo")),
        ("carta", b"{\\rtf1 segredo}", Some("segredo")),
        ("diario", b"\xFF\xFEs\0e\0g\0r\0e\0d\0o\0", Some("segredo")),
        ("ls", b"\x7FELF\0\0segredo", None),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        assert!(is_content_path(&path));
        assert_eq!(content(&path).as_deref().map(str::trim), text, "{name}");
    }
}

/// Web applications export a page under a Word name.
#[test]
fn html_in_doc_reads_as_page() {
    let dir = temporary_extract_dir("htmldoc");
    let path = dir.join("relatorio.doc");
    std::fs::write(
        &path,
        "\n<HTML xmlns:o=\"x\"><title>Notas</title><p>segredo</p></HTML>",
    )
    .unwrap();
    let Described {
        text,
        declared_title,
        ..
    } = described(&path).unwrap();
    assert_eq!(declared_title.as_deref(), Some("Notas"));
    assert!(
        text.contains("segredo") && !text.contains("xmlns"),
        "{text:?}"
    );
}

#[test]
fn misnamed_office_document_read() {
    let dir = temporary_extract_dir("misnamed-office");
    let word = [("word/document.xml", "<w:p><w:t>segredo</w:t></w:p>")];
    let sheet = [
        ("xl/workbook.xml", "<workbook/>"),
        ("xl/sharedStrings.xml", "<sst><si><t>segredo</t></si></sst>"),
    ];
    let writer = [("content.xml", "<text:p>segredo</text:p>")];
    for (name, parts) in [
        ("word.doc", &word[..]),
        ("word.rtf", &word),
        ("word.odt", &word),
        ("sheet.docx", &sheet),
        ("writer.doc", &writer),
        ("writer.docx", &writer),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, office_zip(parts).into_inner()).unwrap();
        assert_eq!(content(&path).as_deref(), Some("segredo\n"), "{name}");
    }
}

#[test]
fn epub_spine_is_bounded() {
    let long = "a".repeat(10_000);
    let repeated = "<itemref idref=\"c\"/>".repeat(5_000);
    let package =
        format!(r#"<package><item id="c" href="{long}"/><spine>{repeated}</spine></package>"#);
    assert_eq!(epub_spine(package.as_bytes()).1, [long]);

    let (mut items, mut refs) = (String::new(), String::new());
    for i in 0..=MAX_EPUB_PARTS {
        items.push_str(&format!(r#"<item id="c{i}" href="{i}.xhtml"/>"#));
        refs.push_str(&format!(r#"<itemref idref="c{i}"/>"#));
    }
    let package = format!("<package>{items}<spine>{refs}</spine></package>");
    assert_eq!(epub_spine(package.as_bytes()).1.len(), MAX_EPUB_PARTS);
}

#[test]
fn docx_page_split_by_rendered_break() {
    let dir = temporary_extract_dir("docxpages");
    let path = dir.join("p.docx");
    {
        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        zw.start_file("word/document.xml", stored_zip_options())
            .unwrap();
        zw.write_all(
            br#"<w:document><w:body>
                    <w:p><w:r><w:t>alphaword first</w:t></w:r></w:p>
                    <w:r><w:lastRenderedPageBreak/></w:r>
                    <w:p><w:r><w:t>beta</w:t></w:r><w:r><w:t>word relat&#243;rio</w:t></w:r></w:p>
                </w:body></w:document>"#,
        )
        .unwrap();
        zw.finish().unwrap();
    }
    assert_eq!(pages_with(&path, &["alphaword".to_string()]), vec![1]);
    assert_eq!(pages_with(&path, &["betaword".to_string()]), vec![2]);
    assert_eq!(pages_with(&path, &["relatorio".to_string()]), vec![2]);
    assert!(pages_with(&path, &["missing".to_string()]).is_empty());
}

#[test]
fn docx_without_breaks_reports_no_page() {
    let dir = temporary_extract_dir("docxnobreak");
    let path = dir.join("nb.docx");
    {
        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        zw.start_file("word/document.xml", stored_zip_options())
            .unwrap();
        zw.write_all(br#"<w:document><w:body><w:p><w:r><w:t>soloword present</w:t></w:r></w:p></w:body></w:document>"#)
                .unwrap();
        zw.finish().unwrap();
    }
    assert!(pages_with(&path, &["soloword".to_string()]).is_empty());
}

#[test]
fn pptx_slides_sort_by_number() {
    let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for name in [
        "ppt/slides/slide10.xml",
        "ppt/slides/slide2.xml",
        "ppt/slides/_rels/slide1.xml.rels",
        "ppt/notesSlides/notesSlide1.xml",
        "ppt/slides/slide1.xml",
    ] {
        zw.start_file(name, stored_zip_options()).unwrap();
    }
    let zip = capped_zip(zw.finish().unwrap()).unwrap();
    assert_eq!(
        slide_names(&zip),
        [
            "ppt/slides/slide1.xml",
            "ppt/slides/slide2.xml",
            "ppt/slides/slide10.xml"
        ]
    );
}

#[test]
fn zip_entries_match_stored_bytes() {
    let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for name in ["plain.xml", "QQ.xml"] {
        zw.start_file(name, stored_zip_options()).unwrap();
    }
    // Store the second name as CP437 bytes, which `by_name` decodes to "Çü".
    let mut bytes = zw.finish().unwrap().into_inner();
    for at in 0..bytes.len() - 1 {
        if bytes[at..].starts_with(b"QQ.xml") {
            bytes[at..at + 2].copy_from_slice(&[0x80, 0x81]);
        }
    }
    let mut zip = capped_zip(std::io::Cursor::new(bytes)).unwrap();
    assert!(zip.by_name("Çü.xml").is_ok());
    assert!(zip_entry(&mut zip, "Çü.xml").is_err());
    assert!(zip_entry(&mut zip, "plain.xml").is_ok());
}

#[test]
fn late_header_is_no_text() {
    let _lock = crate::test_env::env_lock();
    let dir = temporary_extract_dir("late-header");
    let pdf = dir.join("scan.pdf");
    std::fs::write(&pdf, "\n%PDF-1.4\n1 0 obj<</Type/Catalog>>endobj\n").unwrap();
    assert_eq!(content(&pdf), None);
    let rtf = dir.join("letter.rtf");
    std::fs::write(&rtf, "\n{\\rtf1 segredo}").unwrap();
    assert_eq!(content(&rtf).as_deref().map(str::trim), Some("segredo"));
}

/// Looking for a repeated name costs minutes of CPU on a crafted element.
#[test]
fn repeated_attributes_read_plainly() {
    let element = quick_xml::events::BytesStart::from_content(r#"c a="1" a="2" t="str""#, 1);
    let names: Vec<_> = attributes(&element)
        .map(|attribute| attribute.key.as_ref().to_owned())
        .collect();
    assert_eq!(names, ["a", "a", "t"]);
}

/// The documents are one LibreOffice saved as Word 97 and the smallest PDF with text.
#[test]
fn installed_programs_read_documents() {
    // Another test's stand-ins would come first on `PATH`.
    let _lock = crate::test_env::env_lock();
    let dir = temporary_extract_dir("installed");
    let word = dir.join("-report.doc");
    std::fs::write(&word, include_bytes!("fixtures/word97.doc")).unwrap();
    let text = content(&word).expect("antiword gives the text");
    assert!(text.contains("Relatório da reunião\n"), "{text:.80}");
    assert!(text.contains("Parágrafo 60: ação, coração, preço de €60,00"));

    let pdf = dir.join("-page.pdf");
    let page = b"BT /F 12 Tf 20 20 Td (Cora\\347\\343o) Tj ET";
    let mut source = b"%PDF-1.4
1 0 obj <</Type/Catalog/Pages 2 0 R>> endobj
2 0 obj <</Type/Pages/Kids[3 0 R]/Count 1>> endobj
3 0 obj <</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]/Contents 4 0 R
/Resources<</Font<</F<</Type/Font/Subtype/Type1/BaseFont/Helvetica
/Encoding/WinAnsiEncoding>>>>>>>> endobj
"
    .to_vec();
    source.extend_from_slice(format!("4 0 obj <</Length {}>> stream\n", page.len()).as_bytes());
    source.extend_from_slice(page);
    source.extend_from_slice(b"\nendstream endobj\ntrailer <</Root 1 0 R>>\n%%EOF\n");
    std::fs::write(&pdf, source).unwrap();
    assert_eq!(content(&pdf).as_deref().map(str::trim), Some("Coração"));
}

#[test]
fn doc_files_route_by_content() {
    let _programs = crate::test_env::fake_programs(&[
        ("antiword", "#!/bin/sh\necho \"Relatório $*\"\n"),
        (
            "pdftotext",
            "#!/bin/sh\ncase \"$*\" in *header.txt*) exit 1;; esac\necho 'Contrato'\n",
        ),
    ]);
    let dir = temporary_extract_dir("doc");
    let word = dir.join("-word.doc");
    let mut ole2 = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    ole2.resize(512, 0);
    std::fs::write(&word, ole2).unwrap();
    let rtf = dir.join("saved-as.doc");
    std::fs::write(
        &rtf,
        br"{\rtf1\ansi{\info{\title Ata}}Ata da reuni\'e3o\par}",
    )
    .unwrap();
    let other = dir.join("other.doc");
    std::fs::write(&other, b"PK\x03\x04\0\0 binary").unwrap();
    let pdf = dir.join("contract.doc");
    std::fs::write(&pdf, b"%PDF-1.4 source").unwrap();
    let named_text = dir.join("contract.txt");
    std::fs::write(&named_text, b"%PDF-1.4 source").unwrap();
    // What only looks like a PDF is still a text.
    let about_pdf = dir.join("header.txt");
    std::fs::write(&about_pdf, b"%PDF- opens every PDF").unwrap();
    let text = dir.join("README.DOC");
    std::fs::write(&text, b"Keymap notes\n").unwrap();

    let word_text = content(&word);
    let rtf_described = described(&rtf);
    let other_text = content(&other);
    let plain_text = content(&text);
    let pdf_texts = [&pdf, &named_text].map(|path| content(path));
    let about_text = content(&about_pdf);

    assert_eq!(
        word_text.as_deref().map(str::trim_end),
        Some(format!("Relatório -m UTF-8.txt -w 0 -- {}", word.display()).as_str())
    );
    let rtf_described = rtf_described.expect("rtf text");
    assert!(rtf_described.text.contains("Ata da reunião"));
    assert_eq!(rtf_described.declared_title.as_deref(), Some("Ata"));
    assert!(other_text.is_none());
    assert_eq!(
        pdf_texts
            .each_ref()
            .map(|text| text.as_deref().map(str::trim)),
        [Some("Contrato"); 2]
    );
    assert_eq!(about_text.as_deref(), Some("%PDF- opens every PDF"));
    assert_eq!(plain_text.as_deref(), Some("Keymap notes\n"));
}

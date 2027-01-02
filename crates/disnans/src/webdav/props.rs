//! PROPPATCH。Windows はファイルを書いた後に日時と属性を設定し、失敗すると、書いたファイルを消す。dav-server は
//! Windows の 4 つの値に、何も保存せずに成功を返すので、保存できる更新日時はここで読み取る。

use std::time::SystemTime;

use xmltree::{Element, XMLNode};

const WINDOWS: &str = "urn:schemas-microsoft-com:";

/// The modification time which a PROPPATCH body asks for. None when it asks for anything but the properties of
/// Windows: dav-server then may not answer success, and nothing must be kept.
pub fn windows_modified(body: &[u8]) -> Option<SystemTime> {
    let update = Element::parse(body).ok()?;
    let mut modified = None;
    for change in elements(&update) {
        for prop in elements(change).filter(|e| e.name == "prop") {
            for property in elements(prop) {
                if change.name != "set" || property.namespace.as_deref() != Some(WINDOWS) {
                    return None;
                }
                if property.name == "Win32LastModifiedTime" {
                    modified = httpdate::parse_http_date(property.get_text()?.trim()).ok();
                }
            }
        }
    }
    modified
}

fn elements(parent: &Element) -> impl Iterator<Item = &Element> {
    parent.children.iter().filter_map(XMLNode::as_element)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    fn update(change: &str, properties: &str) -> Vec<u8> {
        format!(
            r#"<?xml version="1.0" encoding="utf-8" ?><D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:"><D:{change}><D:prop>{properties}</D:prop></D:{change}></D:propertyupdate>"#
        )
        .into_bytes()
    }

    #[test]
    fn the_time_windows_sends_is_read() {
        let time =
            "<Z:Win32LastModifiedTime>Mon, 04 Mar 2024 21:07:08 GMT</Z:Win32LastModifiedTime>";
        let attributes = "<Z:Win32FileAttributes>00000020</Z:Win32FileAttributes>";
        let both = format!("{time}{attributes}");
        assert_eq!(
            windows_modified(&update("set", &both)),
            Some(UNIX_EPOCH + Duration::from_secs(1_709_586_428))
        );
        assert_eq!(windows_modified(&update("set", attributes)), None);
        assert_eq!(windows_modified(&update("remove", time)), None);
        let mixed = format!("{time}<D:displayname>x</D:displayname>");
        assert_eq!(windows_modified(&update("set", &mixed)), None);
        assert_eq!(windows_modified(b"x"), None);
    }
}

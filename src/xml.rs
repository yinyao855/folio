//! Foundation XML access for Finder's plist archive.
use objc2::{rc::Retained, AllocAnyThread};
use objc2_foundation::{NSData, NSString, NSXMLDocument, NSXMLNode, NSXMLNodeOptions};

pub(crate) fn document(data: &NSData) -> Option<Retained<NSXMLDocument>> {
    NSXMLDocument::initWithData_options_error(
        NSXMLDocument::alloc(),
        data,
        NSXMLNodeOptions::NodeLoadExternalEntitiesNever | NSXMLNodeOptions::NodePreserveWhitespace,
    )
    .ok()
}

pub(crate) fn nodes(node: &NSXMLNode, xpath: &str) -> Vec<Retained<NSXMLNode>> {
    node.nodesForXPath_error(&NSString::from_str(xpath))
        .map(|nodes| nodes.iter().collect())
        .unwrap_or_default()
}

pub(crate) fn value(node: &NSXMLNode) -> String {
    node.stringValue().map(|s| s.to_string()).unwrap_or_default()
}

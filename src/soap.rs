//! SOAP 1.1 envelopes, for the gateways that still answer in XML.
//!
//! An envelope is built from text this crate wrote, and every value inside it is escaped. A
//! response is read by local element names, whatever namespace the gateway used.

use std::fmt;

/// Why a SOAP response couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SoapError {
    /// The response isn't XML.
    Malformed,
    /// The gateway answered with a SOAP fault.
    Fault {
        /// The fault's code.
        code: String,
        /// The gateway's explanation.
        message: String,
    },
}

impl fmt::Display for SoapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed => f.write_str("the gateway's answer isn't XML"),
            Self::Fault { code, message } => {
                write!(f, "the gateway answered with a fault, `{code}`: {message}")
            }
        }
    }
}

impl std::error::Error for SoapError {}

/// A SOAP 1.1 envelope around one element, which is posted with the action's content type.
#[must_use]
pub fn envelope(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">\
         <soapenv:Header/>\
         <soapenv:Body>{body}</soapenv:Body>\
         </soapenv:Envelope>"
    )
}

/// Escape one value for element text or for an attribute's value.
#[must_use]
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());

    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(character),
        }
    }

    escaped
}

/// Read a SOAP response.
///
/// # Errors
///
/// Fails with [`SoapError::Malformed`] when the response isn't XML.
pub fn parse(xml: &str) -> std::result::Result<roxmltree::Document<'_>, SoapError> {
    roxmltree::Document::parse(xml).map_err(|_| SoapError::Malformed)
}

/// The fault a SOAP response carries, when it carries one.
#[must_use]
pub fn fault(document: &roxmltree::Document<'_>) -> Option<SoapError> {
    let fault = child(document.root(), "Fault")?;

    Some(SoapError::Fault {
        code: child(fault, "faultcode")
            .or_else(|| child(fault, "Code"))
            .map(own_text)?
            .trim()
            .to_owned(),
        message: child(fault, "faultstring")
            .or_else(|| child(fault, "Reason"))
            .or_else(|| child(fault, "detail"))
            .map(own_text)
            .unwrap_or_default()
            .trim()
            .to_owned(),
    })
}

/// One element's text, by the local names of the elements from the envelope's `Body` down.
#[must_use]
pub fn text<'a>(document: &'a roxmltree::Document<'a>, path: &[&str]) -> Option<&'a str> {
    let mut node = child(document.root(), "Body")?;

    for name in path {
        node = child(node, name)?;
    }

    node.text()
}

/// The first element below a node with this local name, in any namespace.
fn child<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    name: &str,
) -> Option<roxmltree::Node<'a, 'input>> {
    node.descendants()
        .skip(1)
        .find(|node| node.is_element() && node.tag_name().name() == name)
}

/// An element's own text: what's directly inside it, with the surrounding space removed.
fn own_text<'a>(node: roxmltree::Node<'a, 'a>) -> &'a str {
    node.text().unwrap_or_default().trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_envelope_carries_its_body_without_opening_a_tag() {
        let body = format!(
            "<amount>{}</amount>",
            escape("12 < 20 & \"quoted\" 'twice'")
        );

        assert_eq!(
            body,
            "<amount>12 &lt; 20 &amp; &quot;quoted&quot; &apos;twice&apos;</amount>"
        );
        assert_eq!(
            envelope(&body),
            concat!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
                "<soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">",
                "<soapenv:Header/><soapenv:Body><amount>12 &lt; 20 &amp; &quot;quoted&quot; &apos;twice&apos;</amount></soapenv:Body>",
                "</soapenv:Envelope>"
            )
        );
        assert_eq!(escape(""), "");
    }

    #[test]
    fn an_answer_is_read_by_local_names_whatever_the_namespace() {
        let document = parse(
            "<?xml version=\"1.0\"?>
             <SOAP-ENV:Envelope xmlns:SOAP-ENV=\"http://schemas.xmlsoap.org/soap/envelope/\"
                 xmlns:ns1=\"urn:PaymentService\">
               <SOAP-ENV:Body>
                 <ns1:verifyResponse>
                   <return>
                     <status>100</status>
                     <amount>12500</amount>
                   </return>
                 </ns1:verifyResponse>
               </SOAP-ENV:Body>
             </SOAP-ENV:Envelope>",
        )
        .unwrap();

        assert_eq!(
            text(&document, &["verifyResponse", "return", "status"]),
            Some("100")
        );
        assert_eq!(text(&document, &["return", "amount"]), Some("12500"));
        assert_eq!(text(&document, &["return", "card"]), None);
        assert_eq!(text(&document, &["missing"]), None);
        assert!(fault(&document).is_none());
    }

    #[test]
    fn a_fault_and_an_answer_that_isnt_xml_are_told_apart() {
        let answer = parse(
            "<?xml version=\"1.0\"?>
             <soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\">
               <soap:Body>
                 <soap:Fault>
                   <faultcode>soap:Server</faultcode>
                   <faultstring> merchant not found </faultstring>
                 </soap:Fault>
               </soap:Body>
             </soap:Envelope>",
        )
        .unwrap();

        assert_eq!(
            fault(&answer),
            Some(SoapError::Fault {
                code: "soap:Server".into(),
                message: "merchant not found".into(),
            })
        );
        assert_eq!(
            parse("<html>502 Bad Gateway").unwrap_err(),
            SoapError::Malformed
        );
        assert_eq!(parse("").unwrap_err(), SoapError::Malformed);
    }
}

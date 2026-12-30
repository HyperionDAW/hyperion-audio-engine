//! Hand-written input texts of the XML golden test: what 1.x wrote, what other programs write,
//! and broken or half markup that a reader meets in the wild.

/// The samples, in recording order.
pub const SAMPLES: [&str; 32] = [
    // An effect state and a plug-in description as 1.x wrote them.
    r#"<?xml version="1.0" encoding="UTF-8"?> <HyperionAdvancedEffectState schemaVersion="2" pluginId="hyperion-stock-effect://hypertoolbox" pluginName="HyperION Utility Strip"><PARAM id="bypass" value="0.0"/><PARAM id="mix" value="100.0"/><PARAM id="p1" value="-0.5"/></HyperionAdvancedEffectState>"#,
    r#"<PLUGIN name="HyperION Utility Strip" format="HyperION Stock" category="Utility / Metering" manufacturer="HyperION" version="1.0" file="hyperion-stock-effect://hypertoolbox" uniqueId="0" isInstrument="0" fileTime="0" numInputs="0" numOutputs="0" isShell="0" uid="0"/>"#,
    // Documents of other programs.
    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<resources>\n    <string name=\"title\">Example &amp; more</string>\n</resources>\n",
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\"\n  \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Name</key>\n  <string>Example</string>\n  <key>Enabled</key>\n  <true/>\n</dict>\n</plist>\n",
    "<?xml version='1.0' standalone='yes'?>\r\n<a:root xmlns:a=\"urn:example:a\" xmlns:b='urn:example:b'>\r\n\t<b:item a:id=\"1\"/>\r\n\t<!-- a comment -->\r\n</a:root>\r\n",
    "<!DOCTYPE note [\n  <!ELEMENT note (#PCDATA)>\n  <!ENTITY who \"reader\">\n]>\n<note>Hello &who;</note>",
    "<list><entry>one</entry><entry>two</entry><entry/><entry></entry></list>",
    "<t>mixed <b>bold</b> and <i>slanted <u>under</u></i> text</t>",
    "<data><![CDATA[a < b && c > d ]] ]]></data>",
    "<v a=\"&lt;&gt;&amp;&quot;&apos;\" b='say \"yes\"' c=\"tab&#9;line&#10;end\"/>",
    "<!doctype html><html><head><meta charset=\"utf-8\"><title>Report</title>",
    "<meta name=\"robots\" content=\"noindex\"/>",
    "<style>body{background:#101418;color:#e0e8f0;padding:24px}",
    // Elements that never close, and closings without an element.
    "<p>Status: <b>",
    "<li>none</li>",
    "<li>",
    "</ul>",
    "</b></p>",
    "</h2><ul class=\"",
    "</body></html>",
    "<h1 id=\"title\">First. <span>Second.</span></h1>",
    // Text that only looks like markup.
    "<EMAIL>",
    "<user-name>",
    "<E-MAIL ADDRESS>",
    "<メールアドレス>",
    "<почта>",
    "<SÄHKÖPOSTI>",
    "< nudge",
    "< -60 dB",
    "<urlopen error [Errno 1] lookup failed>",
    "\u{c} <×\u{8d}ýÛ\u{8d}@\u{7}]ü÷Íu\u{13}÷÷n9ßÎ\u{f}:\u{14}0yÐ\rEà\u{1d}\u{0}\u{b}",
    "",
];

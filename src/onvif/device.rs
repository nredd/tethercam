//! ONVIF Device service handlers.
//!
//! References:
//! - [ONVIF Core Specification, Device management](https://www.onvif.org/specs/core/ONVIF-Core-Specification.pdf)
//! - [ONVIF Device WSDL](https://www.onvif.org/ver10/device/wsdl/devicemgmt.wsdl)

use super::events;
use super::imaging::{self, NS_IMAGING};
use super::ptz::{self, NS_PTZ};
use super::service::Context;
use super::soap::{Element, Fault, NS_DEVICE, NS_EVENTS, NS_MEDIA, escape, text_element};
use super::time::civil_from_unix;

/// Path of the Device service.
pub const DEVICE_PATH: &str = "/onvif/device_service";

/// Answer a Device service operation with the inner XML of the response body.
pub(crate) fn handle(op: &Element, ctx: &Context<'_>) -> Result<String, Fault> {
    if op.namespace.as_deref() != Some(NS_DEVICE) {
        return Err(Fault::action_not_supported());
    }
    match op.name.as_str() {
        "GetSystemDateAndTime" => Ok(system_date_and_time(ctx.now)),
        "GetDeviceInformation" => Ok(device_information(ctx)),
        "GetCapabilities" => capabilities(op, ctx),
        "GetServices" => Ok(services(op, ctx)),
        "GetServiceCapabilities" => Ok(service_capabilities(ctx)),
        "GetScopes" => Ok(scopes(ctx)),
        "GetNetworkInterfaces" => Ok(network_interfaces(ctx)),
        "GetHostname" => Ok(hostname(ctx)),
        _ => Err(Fault::action_not_supported()),
    }
}

fn system_date_and_time(now: i64) -> String {
    let c = civil_from_unix(now);
    let stamp = format!(
        "<tt:Time><tt:Hour>{}</tt:Hour><tt:Minute>{}</tt:Minute><tt:Second>{}</tt:Second></tt:Time>\
         <tt:Date><tt:Year>{}</tt:Year><tt:Month>{}</tt:Month><tt:Day>{}</tt:Day></tt:Date>",
        c.hour, c.minute, c.second, c.year, c.month, c.day
    );
    format!(
        "<tds:GetSystemDateAndTimeResponse><tds:SystemDateAndTime>\
         <tt:DateTimeType>Manual</tt:DateTimeType><tt:DaylightSavings>false</tt:DaylightSavings>\
         <tt:TimeZone><tt:TZ>UTC0</tt:TZ></tt:TimeZone>\
         <tt:UTCDateTime>{stamp}</tt:UTCDateTime><tt:LocalDateTime>{stamp}</tt:LocalDateTime>\
         </tds:SystemDateAndTime></tds:GetSystemDateAndTimeResponse>"
    )
}

fn device_information(ctx: &Context<'_>) -> String {
    let d = ctx.model.device();
    format!(
        "<tds:GetDeviceInformationResponse>{}{}{}{}{}</tds:GetDeviceInformationResponse>",
        text_element("tds:Manufacturer", &d.manufacturer),
        text_element("tds:Model", &d.model),
        text_element("tds:FirmwareVersion", &d.firmware_version),
        text_element("tds:SerialNumber", &d.serial_number),
        text_element("tds:HardwareId", &d.hardware_id),
    )
}

fn streaming_capabilities_element() -> &'static str {
    "<tt:StreamingCapabilities><tt:RTPMulticast>false</tt:RTPMulticast>\
     <tt:RTP_TCP>true</tt:RTP_TCP><tt:RTP_RTSP_TCP>true</tt:RTP_RTSP_TCP></tt:StreamingCapabilities>"
}

fn capabilities(op: &Element, ctx: &Context<'_>) -> Result<String, Fault> {
    let has_imaging = ctx.imaging.is_some();
    let has_ptz = ctx.ptz.is_some();
    let mut saw_category = false;
    let mut include_all = false;
    let mut device = false;
    let mut events_cap = false;
    let mut imaging_cap = false;
    let mut media = false;
    let mut ptz_cap = false;

    for child in op.children.iter().filter(|c| c.name == "Category") {
        if child.is_xsi_nil() {
            continue;
        }
        saw_category = true;
        match child.text.trim() {
            "" | "All" => include_all = true,
            "Device" => device = true,
            "Events" if ctx.events => events_cap = true,
            "Imaging" if has_imaging => imaging_cap = true,
            "Media" => media = true,
            "PTZ" if has_ptz => ptz_cap = true,
            "Analytics" | "Events" | "Imaging" | "PTZ" => {
                return Err(Fault::invalid_arg(
                    "ter:NoSuchService",
                    "Requested capability category is not supported",
                ));
            }
            _ => {
                return Err(Fault::invalid_arg(
                    "ter:InvalidCapabilityCategory",
                    "Unknown capability category",
                ));
            }
        }
    }
    if !saw_category || include_all {
        device = true;
        events_cap = ctx.events;
        imaging_cap = has_imaging;
        media = true;
        ptz_cap = has_ptz;
    }
    let device_xml = device.then(|| {
        format!(
            "<tt:Device><tt:XAddr>{}</tt:XAddr></tt:Device>",
            escape(&ctx.device_url())
        )
    });
    let events_xml = events_cap.then(|| {
        format!(
            "<tt:Events><tt:XAddr>{}</tt:XAddr>\
             <tt:WSSubscriptionPolicySupport>false</tt:WSSubscriptionPolicySupport>\
             <tt:WSPullPointSupport>true</tt:WSPullPointSupport>\
             <tt:WSPausableSubscriptionManagerInterfaceSupport>false\
             </tt:WSPausableSubscriptionManagerInterfaceSupport></tt:Events>",
            escape(&ctx.events_url())
        )
    });
    let imaging_xml = imaging_cap.then(|| {
        format!(
            "<tt:Imaging><tt:XAddr>{}</tt:XAddr></tt:Imaging>",
            escape(&ctx.imaging_url())
        )
    });
    let media_xml = media.then(|| {
        format!(
            "<tt:Media><tt:XAddr>{}</tt:XAddr>{}</tt:Media>",
            escape(&ctx.media_url()),
            streaming_capabilities_element()
        )
    });
    let ptz_xml = ptz_cap.then(|| {
        format!(
            "<tt:PTZ><tt:XAddr>{}</tt:XAddr></tt:PTZ>",
            escape(&ctx.ptz_url())
        )
    });
    let inner = [device_xml, events_xml, imaging_xml, media_xml, ptz_xml]
        .into_iter()
        .flatten()
        .collect::<String>();
    Ok(format!(
        "<tds:GetCapabilitiesResponse><tds:Capabilities>{inner}</tds:Capabilities></tds:GetCapabilitiesResponse>"
    ))
}

fn device_capabilities_xml(ipv6: bool) -> String {
    format!(
        r#"<tds:Capabilities><tds:Network IPFilter="false" ZeroConfiguration="false" IPVersion6="{ipv6}" DynDNS="false"/><tds:Security UsernameToken="true" HttpDigest="true" RELToken="false" TLS1.2="false"/><tds:System DiscoveryResolve="false" DiscoveryBye="false" RemoteDiscovery="false" SystemBackup="false" SystemLogging="false" FirmwareUpgrade="false"/></tds:Capabilities>"#
    )
}

fn services(op: &Element, ctx: &Context<'_>) -> String {
    // Capability details beyond the URLs are only for authenticated callers.
    let include = ctx.authenticated
        && matches!(
            super::xml::optional_child_text(op, "IncludeCapability"),
            Some("true" | "1")
        );
    let entry = |ns: &str, url: &str, caps: &str| {
        format!(
            "<tds:Service><tds:Namespace>{ns}</tds:Namespace><tds:XAddr>{}</tds:XAddr>{}\
             <tds:Version><tt:Major>2</tt:Major><tt:Minor>0</tt:Minor></tds:Version></tds:Service>",
            escape(url),
            if include { caps } else { "" }
        )
    };
    let optional_entry = |enabled: bool, ns: &str, url: String, cap_xml: &str| {
        if enabled {
            entry(
                ns,
                &url,
                &format!("<tds:Capabilities>{cap_xml}</tds:Capabilities>"),
            )
        } else {
            String::new()
        }
    };
    let events_entry = optional_entry(
        ctx.events,
        NS_EVENTS,
        ctx.events_url(),
        events::capabilities_xml(),
    );
    let ptz_entry = optional_entry(
        ctx.ptz.is_some(),
        NS_PTZ,
        ctx.ptz_url(),
        ptz::capabilities_xml(),
    );
    let imaging_entry = optional_entry(
        ctx.imaging.is_some(),
        NS_IMAGING,
        ctx.imaging_url(),
        imaging::capabilities_xml(),
    );
    format!(
        "<tds:GetServicesResponse>{}{}{}{}{}</tds:GetServicesResponse>",
        entry(
            NS_DEVICE,
            &ctx.device_url(),
            &format!(
                "<tds:Capabilities>{}</tds:Capabilities>",
                device_capabilities_xml(ctx.local.is_ipv6())
            )
        ),
        entry(
            NS_MEDIA,
            &ctx.media_url(),
            &format!(
                "<tds:Capabilities>{}</tds:Capabilities>",
                ctx.media_capabilities_xml()
            )
        ),
        events_entry,
        ptz_entry,
        imaging_entry,
    )
}

fn service_capabilities(ctx: &Context<'_>) -> String {
    format!(
        "<tds:GetServiceCapabilitiesResponse>{}</tds:GetServiceCapabilitiesResponse>",
        device_capabilities_xml(ctx.local.is_ipv6())
    )
}

fn scopes(ctx: &Context<'_>) -> String {
    let d = ctx.model.device();
    let item = |s: &str| {
        format!(
            "<tds:Scopes><tt:ScopeDef>Fixed</tt:ScopeDef><tt:ScopeItem>{}</tt:ScopeItem></tds:Scopes>",
            escape(s)
        )
    };
    let list = d.scopes();
    format!(
        "<tds:GetScopesResponse>{}</tds:GetScopesResponse>",
        list.iter().map(|s| item(s)).collect::<String>()
    )
}

fn network_interfaces(ctx: &Context<'_>) -> String {
    let resolved = ctx.resolved_network_interface();
    let i = resolved.as_ref().unwrap_or(&ctx.model.device().interface);
    format!(
        "<tds:GetNetworkInterfacesResponse><tds:NetworkInterfaces token=\"{name}\">\
         <tt:Enabled>true</tt:Enabled><tt:Info><tt:Name>{name}</tt:Name>\
         <tt:HwAddress>{mac}</tt:HwAddress><tt:MTU>1500</tt:MTU></tt:Info>\
         </tds:NetworkInterfaces></tds:GetNetworkInterfacesResponse>",
        name = escape(&i.name),
        mac = escape(&i.hw_address),
    )
}

fn hostname(ctx: &Context<'_>) -> String {
    format!(
        "<tds:GetHostnameResponse><tds:HostnameInformation><tt:FromDHCP>false</tt:FromDHCP>{}\
         </tds:HostnameInformation></tds:GetHostnameResponse>",
        text_element("tt:Name", &ctx.model.device().hostname)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onvif::model::example_model;

    #[test]
    fn capability_categories_and_scope_escaping() {
        let mut model = example_model();
        let mut device = model.device().clone();
        device.model = "Example Cam".into();
        model = super::super::model::DeviceModel::new(
            device,
            model.profiles().to_vec(),
            model.rtsp_port(),
        )
        .unwrap();
        let ctx = Context {
            model: &model,
            local: "192.0.2.10:8080".parse().unwrap(),
            now: 0,
            snapshot: true,
            events: false,
            ptz: None,
            imaging: None,
            authenticated: true,
            network_interface: None,
        };
        let mut op = Element {
            namespace: Some(NS_DEVICE.into()),
            name: "GetCapabilities".into(),
            text: String::new(),
            attributes: vec![],
            children: vec![],
            xsi_nil: false,
        };
        for category in [
            "",
            "Device",
            "Media",
            "Analytics",
            "Events",
            "Imaging",
            "PTZ",
            "unknown",
        ] {
            op.children = vec![Element {
                namespace: None,
                name: "Category".into(),
                text: category.into(),
                attributes: vec![],
                children: vec![],
                xsi_nil: false,
            }];
            let result = handle(&op, &ctx);
            match category {
                "" => assert!(result.is_ok()),
                "Device" => {
                    let xml = result.unwrap();
                    assert!(xml.contains("<tt:Device>"));
                    assert!(!xml.contains("<tt:Media>"));
                }
                "Media" => {
                    let xml = result.unwrap();
                    assert!(!xml.contains("<tt:Device>"));
                    assert!(xml.contains("<tt:Media>"));
                }
                _ => assert!(result.is_err()),
            }
        }
        op.name = "GetServices".into();
        op.children[0].name = "IncludeCapability".into();
        op.children[0].text = "1".into();
        assert!(handle(&op, &ctx).unwrap().contains("UsernameToken"));
        assert!(!handle(&op, &ctx).unwrap().contains(NS_EVENTS));
        let with_events = Context {
            events: true,
            ..ctx
        };
        let services_with_events = handle(&op, &with_events).unwrap();
        assert!(services_with_events.contains(NS_EVENTS));
        assert!(services_with_events.contains("WSPullPointSupport=\"true\""));
        op.name = "GetCapabilities".into();
        op.children[0].name = "Category".into();
        op.children[0].text = "Events".into();
        let events_cap = handle(&op, &with_events).unwrap();
        assert!(events_cap.contains("<tt:Events>"));
        assert!(!events_cap.contains("<tt:Device>"));
        assert!(!events_cap.contains("<tt:Media>"));
        op.children[0].text = "All".into();
        let all_caps = handle(&op, &with_events).unwrap();
        assert!(all_caps.contains("<tt:Events>"));
        assert!(all_caps.contains("<tt:Device>"));
        assert!(all_caps.contains("<tt:Media>"));
        assert!(!all_caps.contains("<tt:PTZ>"));
        assert!(!all_caps.contains("<tt:Imaging>"));
        op.name = "GetScopes".into();
        assert!(scopes(&ctx).contains("Example%20Cam"));
        op.namespace = None;
        assert!(handle(&op, &ctx).is_err());
    }

    #[test]
    fn ptz_and_imaging_opt_in_capabilities_and_services() {
        let model = example_model();
        let ptz = super::super::ptz::FakePtzController::default();
        let imaging = super::super::imaging::FakeImagingController::default();
        let ctx = Context {
            model: &model,
            local: "192.0.2.10:8080".parse().unwrap(),
            now: 0,
            snapshot: true,
            events: true,
            ptz: Some(&ptz),
            imaging: Some(&imaging),
            authenticated: true,
            network_interface: None,
        };
        let mut op = Element {
            namespace: Some(NS_DEVICE.into()),
            name: "GetCapabilities".into(),
            text: String::new(),
            attributes: vec![],
            children: vec![Element {
                namespace: None,
                name: "Category".into(),
                text: "All".into(),
                attributes: vec![],
                children: vec![],
                xsi_nil: false,
            }],
            xsi_nil: false,
        };
        let all_with_ctrl = handle(&op, &ctx).unwrap();
        assert!(all_with_ctrl.contains(
            "<tt:PTZ><tt:XAddr>http://192.0.2.10:8080/onvif/ptz_service</tt:XAddr></tt:PTZ>"
        ));
        assert!(all_with_ctrl.contains("<tt:Imaging><tt:XAddr>http://192.0.2.10:8080/onvif/imaging_service</tt:XAddr></tt:Imaging>"));
        op.children[0].text = "PTZ".into();
        let ptz_only = handle(&op, &ctx).unwrap();
        assert!(ptz_only.contains("<tt:PTZ>"));
        assert!(!ptz_only.contains("<tt:Imaging>"));
        op.children[0].text = "Imaging".into();
        let imaging_only = handle(&op, &ctx).unwrap();
        assert!(imaging_only.contains("<tt:Imaging>"));
        assert!(!imaging_only.contains("<tt:PTZ>"));
        op.name = "GetServices".into();
        op.children[0].name = "IncludeCapability".into();
        op.children[0].text = "1".into();
        let services_with_ctrl = handle(&op, &ctx).unwrap();
        assert!(services_with_ctrl.contains(NS_PTZ));
        assert!(services_with_ctrl.contains(NS_IMAGING));
        assert!(services_with_ctrl.contains("MoveStatus=\"true\""));
        assert!(services_with_ctrl.contains("ImageStabilization=\"false\""));
    }

    #[test]
    fn capabilities_unions_multiple_categories_and_validates_trailing_entries() {
        let model = example_model();
        let ptz = super::super::ptz::FakePtzController::default();
        let imaging = super::super::imaging::FakeImagingController::default();
        let ctx_all = Context {
            model: &model,
            local: "192.0.2.10:8080".parse().unwrap(),
            now: 0,
            snapshot: true,
            events: true,
            ptz: Some(&ptz),
            imaging: Some(&imaging),
            authenticated: true,
            network_interface: None,
        };
        let ctx_minimal = Context {
            events: false,
            ptz: None,
            imaging: None,
            ..ctx_all
        };
        let make_caps = |categories: &[&str]| Element {
            namespace: Some(NS_DEVICE.into()),
            name: "GetCapabilities".into(),
            text: String::new(),
            attributes: vec![],
            children: categories
                .iter()
                .map(|cat| Element {
                    namespace: None,
                    name: "Category".into(),
                    text: (*cat).into(),
                    attributes: vec![],
                    children: vec![],
                    xsi_nil: false,
                })
                .collect(),
            xsi_nil: false,
        };

        // Omitted Category returns all enabled services.
        let omitted = handle(&make_caps(&[]), &ctx_all).unwrap();
        assert!(omitted.contains("<tt:Device>"));
        assert!(omitted.contains("<tt:Events>"));
        assert!(omitted.contains("<tt:Imaging>"));
        assert!(omitted.contains("<tt:Media>"));
        assert!(omitted.contains("<tt:PTZ>"));

        // Union of Device + Media returns both and nothing else.
        let dev_media = handle(&make_caps(&["Device", "Media"]), &ctx_all).unwrap();
        assert!(dev_media.contains("<tt:Device>"));
        assert!(dev_media.contains("<tt:Media>"));
        assert!(!dev_media.contains("<tt:Events>"));
        assert!(!dev_media.contains("<tt:Imaging>"));
        assert!(!dev_media.contains("<tt:PTZ>"));

        // Union of All + Media deduplicates elements cleanly.
        let all_media = handle(&make_caps(&["All", "Media"]), &ctx_all).unwrap();
        assert_eq!(all_media.matches("<tt:Media>").count(), 1);
        assert!(all_media.contains("<tt:Device>"));
        assert!(all_media.contains("<tt:Events>"));
        assert!(all_media.contains("<tt:PTZ>"));

        // Trailing invalid or unsupported categories must never be ignored after valid ones.
        for (categories, ctx, expected_subcode) in [
            (
                ["All", "Bogus"].as_slice(),
                &ctx_all,
                "ter:InvalidCapabilityCategory",
            ),
            (
                ["Device", "Invalid"].as_slice(),
                &ctx_all,
                "ter:InvalidCapabilityCategory",
            ),
            (
                ["All", "Analytics"].as_slice(),
                &ctx_all,
                "ter:NoSuchService",
            ),
            (
                ["Device", "Events"].as_slice(),
                &ctx_minimal,
                "ter:NoSuchService",
            ),
        ] {
            let fault = handle(&make_caps(categories), ctx).unwrap_err();
            assert_eq!(
                fault.subcodes,
                vec!["ter:InvalidArgVal", expected_subcode],
                "{categories:?}"
            );
        }
    }

    #[test]
    fn capabilities_and_services_handle_xsi_nil() {
        use crate::onvif::soap::{Envelope, NS_SOAP12, SoapLimits};

        let model = example_model();
        let ptz = super::super::ptz::FakePtzController::default();
        let imaging = super::super::imaging::FakeImagingController::default();
        let ctx = Context {
            model: &model,
            local: "192.0.2.10:8080".parse().unwrap(),
            now: 0,
            snapshot: true,
            events: true,
            ptz: Some(&ptz),
            imaging: Some(&imaging),
            authenticated: true,
            network_interface: None,
        };
        let parse_op = |body: &str| {
            let xml = format!(
                r#"<s:Envelope xmlns:s="{NS_SOAP12}" xmlns:tds="{NS_DEVICE}" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><s:Body>{body}</s:Body></s:Envelope>"#
            );
            Envelope::parse(xml.as_bytes(), &SoapLimits::default())
                .unwrap()
                .operation
        };

        // Single nil Category and nil Category with bogus text both act as omitted.
        for body in [
            r#"<tds:GetCapabilities><tds:Category xsi:nil="true"/></tds:GetCapabilities>"#,
            r#"<tds:GetCapabilities><tds:Category xsi:nil="1">Bogus</tds:Category></tds:GetCapabilities>"#,
            "<tds:GetCapabilities><tds:Category/></tds:GetCapabilities>",
        ] {
            let xml = handle(&parse_op(body), &ctx).unwrap();
            assert!(xml.contains("<tt:Device>"), "{body}: {xml}");
            assert!(xml.contains("<tt:Media>"), "{body}: {xml}");
            assert!(xml.contains("<tt:Events>"), "{body}: {xml}");
            assert!(xml.contains("<tt:PTZ>"), "{body}: {xml}");
            assert!(xml.contains("<tt:Imaging>"), "{body}: {xml}");
        }

        // Nil Category followed by Media returns only Media; xsi:nil="false" is parsed normally.
        for body in [
            r#"<tds:GetCapabilities><tds:Category xsi:nil="true"/><tds:Category>Media</tds:Category></tds:GetCapabilities>"#,
            r#"<tds:GetCapabilities><tds:Category xsi:nil="false">Media</tds:Category></tds:GetCapabilities>"#,
        ] {
            let xml = handle(&parse_op(body), &ctx).unwrap();
            assert!(xml.contains("<tt:Media>"), "{body}: {xml}");
            assert!(!xml.contains("<tt:Device>"), "{body}: {xml}");
            assert!(!xml.contains("<tt:Events>"), "{body}: {xml}");
            assert!(!xml.contains("<tt:PTZ>"), "{body}: {xml}");
            assert!(!xml.contains("<tt:Imaging>"), "{body}: {xml}");
        }

        let bad_non_nil = handle(
            &parse_op(
                r#"<tds:GetCapabilities><tds:Category xsi:nil="false">Bogus</tds:Category></tds:GetCapabilities>"#,
            ),
            &ctx,
        )
        .unwrap_err();
        assert_eq!(
            bad_non_nil.subcodes,
            vec!["ter:InvalidArgVal", "ter:InvalidCapabilityCategory"]
        );

        // GetServices IncludeCapability treats xsi:nil="true" / "1" as omitted (false) even with
        // truthy body text, while xsi:nil="false" still honors "1" / "true".
        for body in [
            r#"<tds:GetServices><tds:IncludeCapability xsi:nil="true">true</tds:IncludeCapability></tds:GetServices>"#,
            r#"<tds:GetServices><tds:IncludeCapability xsi:nil="1">1</tds:IncludeCapability></tds:GetServices>"#,
        ] {
            let xml = handle(&parse_op(body), &ctx).unwrap();
            assert!(!xml.contains("UsernameToken"), "{body}: {xml}");
        }
        for body in [
            r#"<tds:GetServices><tds:IncludeCapability xsi:nil="false">1</tds:IncludeCapability></tds:GetServices>"#,
            r#"<tds:GetServices><tds:IncludeCapability xsi:nil="false">true</tds:IncludeCapability></tds:GetServices>"#,
        ] {
            let xml = handle(&parse_op(body), &ctx).unwrap();
            assert!(xml.contains("UsernameToken"), "{body}: {xml}");
        }
    }

    #[derive(Debug)]
    struct StubInterfaceSource;

    impl super::super::service::NetworkInterfaceSource for StubInterfaceSource {
        fn network_interface(
            &self, local_ip: std::net::IpAddr,
        ) -> Option<super::super::model::NetworkInterface> {
            match local_ip.to_string().as_str() {
                "192.0.2.10" => Some(super::super::model::NetworkInterface {
                    name: "enp1s0".into(),
                    hw_address: "12:34:56:78:9A:BC".into(),
                }),
                "198.51.100.10" => Some(super::super::model::NetworkInterface {
                    name: "eth1".into(),
                    hw_address: "00:00:00:00:00:00".into(),
                }),
                _ => None,
            }
        }
    }

    #[test]
    fn network_interfaces_prefers_valid_resolved_interface_and_falls_back() {
        let model = example_model();
        let source = StubInterfaceSource;
        let op = Element {
            namespace: Some(NS_DEVICE.into()),
            name: "GetNetworkInterfaces".into(),
            text: String::new(),
            attributes: vec![],
            children: vec![],
            xsi_nil: false,
        };
        let make_ctx = |addr: &str, resolver| Context {
            model: &model,
            local: addr.parse().unwrap(),
            now: 0,
            snapshot: false,
            events: false,
            ptz: None,
            imaging: None,
            authenticated: true,
            network_interface: resolver,
        };

        let resolved = handle(&op, &make_ctx("192.0.2.10:8080", Some(&source))).unwrap();
        assert!(resolved.contains("token=\"enp1s0\""), "{resolved}");
        assert!(resolved.contains("<tt:Name>enp1s0</tt:Name>"), "{resolved}");
        assert!(
            resolved.contains("<tt:HwAddress>12:34:56:78:9a:bc</tt:HwAddress>"),
            "{resolved}"
        );

        for fallback_addr in ["198.51.100.10:8080", "203.0.113.10:8080"] {
            let xml = handle(&op, &make_ctx(fallback_addr, Some(&source))).unwrap();
            assert!(xml.contains("token=\"eth0\""), "{fallback_addr}: {xml}");
            assert!(
                xml.contains("<tt:HwAddress>02:00:00:00:00:01</tt:HwAddress>"),
                "{fallback_addr}: {xml}"
            );
        }

        let without_source = handle(&op, &make_ctx("192.0.2.10:8080", None)).unwrap();
        assert!(without_source.contains("<tt:HwAddress>02:00:00:00:00:01</tt:HwAddress>"));
    }

    #[test]
    fn ipv6_capability_reflects_canonical_local_address() {
        use std::sync::Arc;

        use crate::onvif::auth::Credentials;
        use crate::onvif::auth::wsse::UsernameToken;
        use crate::onvif::service::{OnvifService, ServiceRequest};
        use crate::onvif::time::{ManualClock, format_datetime};

        const NOW: i64 = 1_750_000_000;
        let service = OnvifService::with_digest_secret(
            example_model(),
            Credentials::new("operator", "synthetic-pass").unwrap(),
            Arc::new(ManualClock::new(NOW)),
            [9; 32],
        );
        let created = format_datetime(NOW);
        assert_eq!(
            device_capabilities_xml(true),
            r#"<tds:Capabilities><tds:Network IPFilter="false" ZeroConfiguration="false" IPVersion6="true" DynDNS="false"/><tds:Security UsernameToken="true" HttpDigest="true" RELToken="false" TLS1.2="false"/><tds:System DiscoveryResolve="false" DiscoveryBye="false" RemoteDiscovery="false" SystemBackup="false" SystemLogging="false" FirmwareUpgrade="false"/></tds:Capabilities>"#
        );
        assert_eq!(
            device_capabilities_xml(false),
            r#"<tds:Capabilities><tds:Network IPFilter="false" ZeroConfiguration="false" IPVersion6="false" DynDNS="false"/><tds:Security UsernameToken="true" HttpDigest="true" RELToken="false" TLS1.2="false"/><tds:System DiscoveryResolve="false" DiscoveryBye="false" RemoteDiscovery="false" SystemBackup="false" SystemLogging="false" FirmwareUpgrade="false"/></tds:Capabilities>"#
        );
        let cases = [
            ("[2001:db8::10]:8080", "IPVersion6=\"true\""),
            ("192.0.2.10:8080", "IPVersion6=\"false\""),
            ("[::ffff:192.0.2.10]:8080", "IPVersion6=\"false\""),
        ];
        let ops = [
            "<tds:GetServiceCapabilities/>",
            "<tds:GetServices><tds:IncludeCapability>true</tds:IncludeCapability>\
             </tds:GetServices>",
        ];

        for (index, (local, expected)) in cases.into_iter().enumerate() {
            for (op_idx, op_xml) in ops.into_iter().enumerate() {
                let nonce = format!("nonce-ipv6-{index}-{op_idx}");
                let security = UsernameToken::digest_for(
                    "operator",
                    "synthetic-pass",
                    nonce.as_bytes(),
                    &created,
                )
                .to_header_xml();
                let body = format!(
                    "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
                     xmlns:tds=\"{NS_DEVICE}\"><s:Header>{security}</s:Header>\
                     <s:Body>{op_xml}</s:Body></s:Envelope>"
                );
                let resp = service.handle(&ServiceRequest {
                    method: "POST",
                    target: DEVICE_PATH,
                    authorization: None,
                    body: body.as_bytes(),
                    local: local.parse().unwrap(),
                });
                assert_eq!(resp.status, 200, "{local} {op_xml}");
                let xml = String::from_utf8(resp.body).unwrap();
                assert!(xml.contains(expected), "{local} {op_xml}: {xml}");
            }
        }
    }
}

/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Whether Windows' firewall lets other computers reach the server, where it is told to answer them.
//!
//! A browser on another computer that the firewall keeps out gets no answer at all, so nothing on its
//! side can say why. The server says it here, in its window and its log: Windows has a new network as
//! public, where the installer's rule does not count, and a program without a rule waits for the
//! user's answer to a question that may be behind another window, or was answered with Cancel.
//!
//! The rules are read as Windows applies them: one that refuses goes before one that lets in, and
//! without either the network's default stands. A firewall of another maker is not seen. Only the
//! networks count that Windows shows its user: the firewall also has a public one for the switch of
//! virtual machines and containers, which nobody can set to private and no other computer is in.

use std::path::Path;
use std::time::Duration;

use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetFwPolicy2, INetFwRule, INetFwRule3, NET_FW_ACTION_ALLOW, NET_FW_PROFILE_TYPE2,
    NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC, NET_FW_RULE_DIR_IN,
    NetFwPolicy2,
};
use windows::Win32::Networking::NetworkListManager::{
    INetworkListManager, NLM_ENUM_NETWORK_CONNECTED, NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED,
    NLM_NETWORK_CATEGORY_PRIVATE, NetworkListManager,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IDispatch,
};
use windows::Win32::System::Ole::IEnumVARIANT;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Interface as _};

/// How long after its start the server looks first, by when Windows has asked where it is going to.
const FIRST: Duration = Duration::from_secs(3);
/// The longest time between two looks while the server is out of reach. Each reads some hundred rules.
const SLOWEST: Duration = Duration::from_secs(600);

const TCP: i32 = 6;
const ANY_PROTOCOL: i32 = 256;

/// A kind of network, of which every one Windows knows is one.
#[derive(Clone, Copy, Debug)]
struct Network {
    /// Its bit in the profiles of a rule.
    profile: NET_FW_PROFILE_TYPE2,
    /// The firewall is on there.
    guarded: bool,
    /// It refuses everything there, whatever the rules say.
    shut: bool,
    /// It lets in what no rule names.
    open: bool,
}

/// A rule on connections that come in, for this program or for every one.
#[derive(Clone, Debug)]
struct Rule {
    lets_in: bool,
    profiles: i32,
    ports: String,
}

impl Rule {
    fn is_for(&self, port: u16) -> bool {
        let named = |part: &str| match part.split_once('-') {
            Some((from, to)) => matches!(
                (from.trim().parse(), to.trim().parse()),
                (Ok(from), Ok(to)) if (from..=to).contains(&port)
            ),
            None => part.trim().parse() == Ok(port),
        };
        matches!(self.ports.trim(), "" | "*") || self.ports.split(',').any(named)
    }
}

/// Why no other computer reaches `port` through `network`; `None` where one may.
fn refusal(network: Network, rules: &[Rule], port: u16) -> Option<String> {
    if !network.guarded {
        return None;
    }
    let kind = match network.profile {
        NET_FW_PROFILE2_DOMAIN => "a domain's",
        NET_FW_PROFILE2_PRIVATE => "private",
        _ => "public",
    };
    let named: Vec<&Rule> = rules.iter().filter(|rule| rule.is_for(port)).collect();
    let mut here = named
        .iter()
        .filter(|rule| rule.profiles & network.profile.0 != 0);
    // Windows makes the rules that refuse a program as it asks about it, not as it is answered.
    let allow = "Answer the question of Windows if it still stands open, or allow the program as administrator, in \
                 Windows' settings under \"Allow an app through firewall\"";
    // The installer's rules let private networks in and keep public ones out. Another choice of
    // network helps nobody where private ones are refused as well, as Cancel may have it.
    let mut private = named
        .iter()
        .filter(|rule| rule.profiles & NET_FW_PROFILE2_PRIVATE.0 != 0)
        .peekable();
    let is_for_private = network.profile == NET_FW_PROFILE2_PUBLIC
        && private.peek().is_some()
        && private.all(|rule| rule.lets_in);
    let refused = here.clone().any(|rule| !rule.lets_in);
    let why = if network.shut {
        "Windows' firewall is set to refuse every connection there".to_string()
    } else if refused && !is_for_private {
        format!(
            "a rule of Windows' firewall refuses this program there. The installer makes one where its permission \
             for private networks was taken back, and Windows as it asks about a program, which it keeps after a \
             Cancel. {allow}"
        )
    } else if !refused && (network.open || here.any(|rule| rule.lets_in)) {
        return None;
    } else if is_for_private {
        "the rule of Windows' firewall that lets this program in is for private networks. Where you trust who else \
         is in this one, choose \"Private network\" in its properties, in Windows' settings under \"Network & \
         internet\""
            .to_string()
    } else {
        format!("no rule of Windows' firewall lets this program in there. {allow}")
    };
    Some(format!(
        "Other computers get no answer at port {port} through the network that Windows has as {kind}: {why}."
    ))
}

/// COM on this thread, until it is dropped.
struct Com;

impl Com {
    fn start() -> windows::core::Result<Self> {
        // SAFETY: ended by the drop, on the same thread, after every interface is gone.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: once for the call that succeeded.
        unsafe { CoUninitialize() };
    }
}

/// The rule, where it is one for the TCP connections that come in to `program`.
fn rule_for(rule: &INetFwRule, program: &str) -> windows::core::Result<Option<Rule>> {
    let applies_to_all = |text: &BSTR| matches!(text.to_string().trim(), "" | "*");
    // SAFETY: each call reads one field of a rule that is there.
    unsafe {
        if rule.Direction()? != NET_FW_RULE_DIR_IN || !rule.Enabled()?.as_bool() {
            return Ok(None);
        }
        if !matches!(rule.Protocol()?, TCP | ANY_PROTOCOL) {
            return Ok(None);
        }
        let named = rule.ApplicationName()?.to_string();
        if !named.is_empty() && !named.eq_ignore_ascii_case(program) {
            return Ok(None);
        }
        // One for a service, or for an application out of the store, is not for this program. The rules of
        // Windows 11 for such applications can lack the package's ID, but name the user whose it is.
        if !rule.ServiceName()?.is_empty() {
            return Ok(None);
        }
        if let Ok(rule) = rule.cast::<INetFwRule3>()
            && !(rule.LocalAppPackageId()?.is_empty() && rule.LocalUserOwner()?.is_empty())
        {
            return Ok(None);
        }
        let lets_in = rule.Action()? == NET_FW_ACTION_ALLOW;
        if !lets_in && !applies_to_all(&rule.RemoteAddresses()?) {
            return Ok(None);
        }
        Ok(Some(Rule {
            lets_in,
            profiles: rule.Profiles()?,
            ports: rule.LocalPorts()?.to_string(),
        }))
    }
}

/// The kinds of the networks this computer is in, as Windows shows them, each by its bit in the profiles
/// of a rule. COM is started on this thread.
fn shown() -> windows::core::Result<i32> {
    let mut kinds = 0;
    // SAFETY: every interface is this function's, and the list writes no more than the one it is given.
    unsafe {
        let manager: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
        let networks = manager.GetNetworks(NLM_ENUM_NETWORK_CONNECTED)?;
        loop {
            let mut next = [None];
            let mut count = 0;
            if networks.Next(&mut next, Some(&mut count)).is_err() || count == 0 {
                return Ok(kinds);
            }
            let Some(network) = next[0].take() else {
                return Ok(kinds);
            };
            kinds |= match network.GetCategory()? {
                NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED => NET_FW_PROFILE2_DOMAIN,
                NLM_NETWORK_CATEGORY_PRIVATE => NET_FW_PROFILE2_PRIVATE,
                _ => NET_FW_PROFILE2_PUBLIC,
            }
            .0;
        }
    }
}

/// The kinds of `current`, which the firewall guards by now, that count: those `shown`, or all where
/// Windows shows none.
fn counted(current: i32, shown: i32) -> i32 {
    if shown == 0 { current } else { current & shown }
}

/// Why other computers reach none or not all of `ports`, a sentence for each port and network; empty
/// where they may, and `None` while this computer is in no network, or the firewall has not followed a
/// change of one yet.
fn look(ports: &[u16], program: &Path) -> windows::core::Result<Option<Vec<String>>> {
    let _com = Com::start()?;
    // SAFETY: COM is started on this thread, and every interface goes before it ends.
    unsafe {
        let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
        let shown = shown().unwrap_or_else(|error| {
            log::debug!(target: "server", "Windows' networks could not be listed: {error}");
            0
        });
        let current = counted(policy.CurrentProfileTypes()?, shown);
        let is = VARIANT_BOOL::as_bool;
        let mut networks = Vec::new();
        for profile in [
            NET_FW_PROFILE2_DOMAIN,
            NET_FW_PROFILE2_PRIVATE,
            NET_FW_PROFILE2_PUBLIC,
        ] {
            if current & profile.0 != 0 {
                networks.push(Network {
                    profile,
                    guarded: is(policy.get_FirewallEnabled(profile)?),
                    shut: is(policy.get_BlockAllInboundTraffic(profile)?),
                    open: policy.get_DefaultInboundAction(profile)? == NET_FW_ACTION_ALLOW,
                });
            }
        }
        if networks.is_empty() {
            return Ok(None);
        }
        let mut rules = Vec::new();
        if networks.iter().any(|network| network.guarded) {
            let program = program.to_string_lossy();
            let program = program.strip_prefix(r"\\?\").unwrap_or(&program);
            let list: IEnumVARIANT = policy.Rules()?._NewEnum()?.cast()?;
            loop {
                let mut next = [VARIANT::default()];
                let mut count = 0;
                if list.Next(&mut next, &mut count).is_err() || count == 0 {
                    break;
                }
                let rule: INetFwRule = IDispatch::try_from(&next[0])?.cast()?;
                rules.extend(rule_for(&rule, program)?);
            }
        }
        let refusals = networks.iter().flat_map(|network| {
            ports
                .iter()
                .filter_map(|port| refusal(*network, &rules, *port))
        });
        Ok(Some(refusals.collect()))
    }
}

/// Say in the log why other computers do not reach the server at `ports`, again where the reason is
/// another, and that they do once that is so. It ends there, and where nothing keeps them out.
pub async fn watch(ports: Vec<u16>) {
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    let mut said = Vec::new();
    let mut pause = FIRST;
    loop {
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(SLOWEST);
        let (ports, program) = (ports.clone(), program.clone());
        let found = match tokio::task::spawn_blocking(move || look(&ports, &program)).await {
            Ok(Ok(Some(found))) => found,
            Ok(Ok(None)) => continue,
            Ok(Err(error)) => {
                log::debug!(target: "server", "Windows' firewall could not be read: {error}");
                return;
            }
            Err(_) => return,
        };
        if found.is_empty() {
            if !said.is_empty() {
                log::info!(target: "server", "Windows' firewall lets other computers reach the server now.");
            }
            return;
        }
        if found != said {
            for sentence in &found {
                log::warn!(target: "server", "{sentence}");
            }
            said = found;
        }
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::NetworkManagement::WindowsFirewall::NetFwRule;

    use super::*;

    const HOME: Network = Network {
        profile: NET_FW_PROFILE2_PRIVATE,
        guarded: true,
        shut: false,
        open: false,
    };
    const CAFE: Network = Network {
        profile: NET_FW_PROFILE2_PUBLIC,
        ..HOME
    };

    fn rule(lets_in: bool, profiles: i32, ports: &str) -> Rule {
        Rule {
            lets_in,
            profiles,
            ports: ports.to_string(),
        }
    }

    #[test]
    fn a_rule_counts_in_its_networks_and_at_its_ports() {
        let private = NET_FW_PROFILE2_PRIVATE.0;
        let installed = [rule(true, private, "*")];
        assert_eq!(refusal(HOME, &installed, 8080), None);
        let said = refusal(CAFE, &installed, 8080).unwrap();
        assert!(
            said.contains("port 8080 through the network that Windows has as public")
                && said.contains("choose \"Private network\""),
            "{said}"
        );
        let whole = [
            rule(true, private, "*"),
            rule(false, NET_FW_PROFILE2_PUBLIC.0, "*"),
        ];
        assert_eq!(refusal(HOME, &whole, 8080), None);
        assert_eq!(
            refusal(CAFE, &whole, 8080),
            Some(said),
            "whichever keeps it out"
        );
        let cancelled = [rule(true, private, "*"), rule(false, i32::MAX, "*")];
        let said = refusal(CAFE, &cancelled, 8080).unwrap();
        assert!(said.contains("after a Cancel"), "{said}");
        let ports = [rule(true, private, "80, 8000-8090")];
        assert_eq!(refusal(HOME, &ports, 8080), None);
        assert!(refusal(HOME, &ports, 8091).is_some());
        let none = refusal(HOME, &[], 8080).unwrap();
        assert!(
            none.contains("has as private: no rule") && none.contains("still stands open"),
            "{none}"
        );
    }

    #[test]
    fn a_network_that_windows_does_not_show_counts_for_nothing() {
        let (private, public) = (NET_FW_PROFILE2_PRIVATE.0, NET_FW_PROFILE2_PUBLIC.0);
        assert_eq!(counted(private | public, private), private);
        assert_eq!(
            counted(private | public, private | public),
            private | public
        );
        assert_eq!(
            counted(public, private),
            0,
            "the firewall has yet to follow"
        );
        assert_eq!(counted(public, 0), public);
    }

    #[test]
    fn what_refuses_goes_before_what_lets_in() {
        let all = i32::MAX;
        let cancelled = [rule(true, all, "*"), rule(false, all, "*")];
        let said = refusal(HOME, &cancelled, 8080).unwrap();
        assert!(
            said.contains("after a Cancel") && said.contains("still stands open"),
            "{said}"
        );
        let shut = Network { shut: true, ..HOME };
        let said = refusal(shut, &[rule(true, all, "")], 8080).unwrap();
        assert!(said.contains("refuse every connection"), "{said}");
    }

    #[test]
    fn a_network_without_a_guard_lets_everybody_in() {
        for network in [
            Network {
                guarded: false,
                shut: true,
                ..CAFE
            },
            Network { open: true, ..CAFE },
        ] {
            assert_eq!(refusal(network, &[], 8080), None, "{network:?}");
        }
        let refused = [rule(false, i32::MAX, "8080")];
        assert!(refusal(Network { open: true, ..CAFE }, &refused, 8080).is_some());
    }

    #[test]
    fn a_rule_for_an_application_out_of_the_store_is_not_the_servers() {
        let _com = Com::start().unwrap();
        // SAFETY: COM is started on this thread, and the rule is one of its own, in no list of Windows.
        unsafe {
            let rule: INetFwRule3 =
                CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER).unwrap();
            rule.SetDirection(NET_FW_RULE_DIR_IN).unwrap();
            rule.SetEnabled(VARIANT_BOOL::from(true)).unwrap();
            let read = || rule_for(&rule.cast().unwrap(), "selkies.exe").unwrap();
            assert!(read().is_some_and(|rule| rule.lets_in), "for every program");
            rule.SetLocalUserOwner(&BSTR::from("S-1-5-32-545")).unwrap();
            assert!(read().is_none(), "for a user's application");
        }
    }

    /// The rules are read to their end. What they say is the machine's.
    #[test]
    fn the_rules_of_this_windows_are_read() {
        let begun = std::time::Instant::now();
        {
            let _com = Com::start().unwrap();
            println!("the kinds of the networks shown: {:?}", shown());
        }
        match look(&[8080], &std::env::current_exe().unwrap()) {
            Ok(found) => println!("{found:?}, read in {:?}", begun.elapsed()),
            Err(error) => println!("skipped: no firewall to read: {error}"),
        }
    }
}

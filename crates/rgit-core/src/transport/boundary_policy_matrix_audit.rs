//! Exercise the same approval gate that precedes Peer::open. No network,
//! execution adapter or writer is needed for the Cartesian product.
use super::*;
use crate::store::config::{Config, Entry};

fn entry(section: &[u8], sub: &[u8], name: &[u8], value: &[u8]) -> Entry {
    Entry {
        section: section.into(),
        subsection: Some(sub.into()),
        name: name.to_vec(),
        value: Some(value.to_vec()),
    }
}

#[test]
fn url_rewrite_and_repository_policy_product() -> Result<(), Box<dyn std::error::Error>> {
    use Refusal::*;
    let dir = tempfile::tempdir()?;
    let mut repo = crate::write::init(dir.path(), &Default::default())?;
    let options = Options {
        skip_pre_push: true,
        ..Default::default()
    };
    let policies = [
        ("[core]\nhooksPath = custom", Hooks),
        ("[filter \"x\"]\nclean = cmd", Filter),
        ("[filter \"x\"]\nsmudge = cmd", Filter),
        ("[filter \"lfs\"]\nprocess = cmd", Filter),
        ("[filter \"lfs\"]\nrequired = true", Filter),
        ("[core]\nfsmonitor = cmd", FsMonitor),
        ("[credential]\nhelper = cmd", CredentialHelper),
        ("[http]\nsslVerify = false", NetworkOverride),
        ("[core]\nsshCommand = cmd", ExternalSsh),
        ("[core]\naskPass = cmd", AskPass),
        ("[include]\npath = other", ConfigInclude),
        ("[protocol \"file\"]\nallow = always", NetworkOverride),
        ("[protocol \"ext\"]\nallow = always", NetworkOverride),
        ("[protocol]\nallow = always", NetworkOverride),
    ]
    .into_iter()
    .map(|(raw, reason)| {
        let config = Config::parse(raw.as_bytes().to_vec())?;
        Ok((config.entries()[0].clone(), reason))
    })
    .collect::<Result<Vec<_>, crate::store::Error>>()?;
    let urls: &[(&[u8], Option<Refusal>)] = &[
        (b"http://host/r", None),
        (b"https://host/r", None),
        (b"ssh://host/r", None),
        (b"git://host/r", None),
        (b"file:///C:/r", None),
        (b"ext::cmd", Some(RemoteHelper)),
        (b"fd::1", Some(RemoteHelper)),
        (b"bad://host/r", Some(UnsupportedScheme)),
        (b"https://", Some(InvalidUrl)),
        (b"ssh:///r", Some(InvalidUrl)),
        (b"http://host/\x01r", Some(InvalidUrl)),
        (b"https://host/r\n", Some(InvalidUrl)),
        (b"ssh://host/\0r", Some(InvalidUrl)),
        (b"file:///C:/%00", Some(InvalidUrl)),
    ];
    let mut count = 0;
    for &(url, invalid) in urls {
        for service in [SshService::Upload, SshService::Receive] {
            let push = service == SshService::Receive;
            let general = entry(b"url", url, b"insteadof", b"alias");
            let pushing = entry(b"url", url, b"pushinsteadof", b"alias");
            // A matching second hop must never run. A push-only rule must
            // leave fetch alone, and an explicit pushurl uses general rules.
            let second = entry(b"url", b"ext::second", b"insteadof", url);
            let second_push = entry(b"url", b"fd::2", b"pushinsteadof", url);
            let fallback = b"https://fallback/r".as_slice();
            let alternate = entry(b"url", fallback, b"insteadof", b"alias");
            let alias = b"alias".as_slice();
            for (remote, rules, expected) in [
                (url, vec![], url),
                (alias, vec![general.clone()], url),
                (alias, vec![pushing.clone()], if push { url } else { alias }),
                (alias, vec![general.clone(), second.clone()], url),
                (
                    alias,
                    vec![alternate, pushing.clone(), second, second_push],
                    if push { url } else { fallback },
                ),
                (
                    b"origin",
                    vec![
                        entry(b"remote", b"origin", b"url", alias),
                        entry(b"remote", b"origin", b"pushurl", alias),
                        general,
                        entry(b"url", fallback, b"pushinsteadof", alias),
                    ],
                    url,
                ),
            ] {
                for policy in std::iter::once(None).chain(policies.iter().map(Some)) {
                    let mut entries = rules.clone();
                    if let Some((setting, _)) = policy {
                        entries.push(setting.clone());
                    }
                    repo.inner.set_test_config(entries);
                    let result = approve(Some(&repo), remote, service, &options).map(|a| a.url);
                    let refused = if expected == url { invalid } else { None };
                    let reason = refused.or_else(|| policy.map(|(_, reason)| *reason));
                    if push && expected == b"git://host/r" {
                        assert!(
                            matches!(
                                result,
                                Err(Error::Protocol("the git:// transport is read-only"))
                            ),
                            "{result:?}"
                        );
                    } else if let Some(reason) = reason {
                        assert!(
                            matches!(result, Err(Error::Refused(actual)) if actual == reason),
                            "case {count}, {service:?} {expected:?}, expected {reason:?}, got {result:?}"
                        );
                    } else {
                        assert_eq!(result?, expected, "case {count}");
                    }
                    count += 1;
                }
            }
        }
    }
    assert_eq!(count, 14 * 2 * 6 * 15);
    Ok(())
}

#[test]
fn refused_fetch_never_dispatches_the_ssh_runner() -> Result<(), Box<dyn std::error::Error>> {
    struct NoDispatch;
    impl SshRunner for NoDispatch {
        fn open(
            &self,
            _: &SshTarget,
            _: SshService,
            _: &SshSettings,
            _: &Cancellation,
        ) -> io::Result<Box<dyn SshSession>> {
            panic!("SSH dispatch before approval");
        }
    }

    let dir = tempfile::tempdir()?;
    let repo = crate::write::init(dir.path(), &Default::default())?;
    let git = repo.git_dir();
    let config = b"[url \"ssh://host/\"]\ninsteadOf = alias:\n[core]\naskPass = prompt\n";
    std::fs::write(git.join("config"), config)?;
    let options = Options {
        ssh_runner: Some(Box::new(NoDispatch)),
        ..Default::default()
    };
    let transport = TransportRepository::discover(dir.path())?;
    assert!(matches!(
        fetch(&transport, b"alias:r", &options),
        Err(Error::Refused(Refusal::AskPass))
    ));
    assert_eq!(std::fs::read(git.join("config"))?, config);
    assert!(!git.join("FETCH_HEAD").exists());
    assert!(!git.join("FETCH_HEAD.lock").exists());
    Ok(())
}

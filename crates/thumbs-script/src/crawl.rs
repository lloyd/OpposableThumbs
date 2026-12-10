//! Reads a whole web app: its page, every script the page loads and every
//! chunk those can load.  `site_scan` stops after a few to stay quick for a
//! model; a map of the API wants all of it, since a screen nobody opened
//! still names the calls it would make.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use crate::connect::Net;
use crate::scan;

/// The most one crawl reads.
const FILES: usize = 3000;
const BYTES: usize = 200 * 1024 * 1024;
const FILE_MAX: usize = 24 * 1024 * 1024;
/// Requests in flight, and how many refusals in a row mean stop asking.
const AT_ONCE: usize = 8;
const REFUSED: usize = 12;
/// Misses in a folder a script names before the rest there are let go.
const HOPELESS: usize = 4;

/// Names of chunks that hold words or a library, never a call to the API.
const DULL: &[&str] = &[
    "locale",
    "/lang/",
    "/langs/",
    "i18n",
    "polyfill",
    "monaco",
    "highlight",
    "emoji",
    "katex",
    "mermaid",
    "pdf.worker",
    "codemirror",
    "ace/mode",
    "/themes/",
];

/// Lists of an app's scripts that builds leave where anyone can read them.
const LISTS: &[&str] = &[
    "/asset-manifest.json",
    "/sw.js",
    "/service-worker.js",
    "/ngsw.json",
    "/.vite/manifest.json",
];

pub struct File {
    pub url: String,
    pub body: String,
}

#[derive(Default)]
pub struct Crawl {
    /// Where the page turned out to be.
    pub url: String,
    pub page: String,
    pub files: Vec<File>,
    /// Scripts that were named and not read, and why.
    pub missed: Vec<(String, String)>,
}

/// Drops scripts of ads, chats and the like: from a host that isn't the
/// site's, isn't named for it, and serves little of its code.
fn strangers(files: &mut Vec<File>, site: &str) {
    use crate::api::{host, owner};
    let label = site.split('.').next().unwrap_or("").to_string();
    let mut by: BTreeMap<String, usize> = BTreeMap::new();
    for f in files.iter() {
        *by.entry(host(&f.url).to_string()).or_default() += 1;
    }
    let all = files.len();
    files.retain(|f| {
        let h = host(&f.url);
        owner(h) == site
            || label.len() > 3 && h.contains(&label)
            || by[h] * 5 >= all
            || anonymous(h)
    });
}

/// Hosting that names nobody: a site's own build often sits there under a
/// made-up name (`d3nj….cloudfront.net`), where another company's code comes
/// from that company's own name.
fn anonymous(host: &str) -> bool {
    const HOSTING: &[&str] = &[
        "cloudfront.net",
        "akamaihd.net",
        "akamaized.net",
        "azureedge.net",
        "azurefd.net",
        "fastly.net",
        "b-cdn.net",
        "r2.dev",
        "storage.googleapis.com",
        "amazonaws.com",
        "edgekey.net",
        "netlify.app",
        "vercel.app",
        "pages.dev",
    ];
    HOSTING
        .iter()
        .any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

/// A place the site's own people build on, or this computer's own network:
/// code there isn't the site's to give, so it's asked for only when the page
/// itself is there too.
fn aside(url: &str, page: &str) -> bool {
    let away = |u: &str| {
        let h = crate::api::host(u)
            .rsplit_once('@')
            .map_or(crate::api::host(u), |(_, h)| h);
        let name = match h.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or(""),
            None => h.split(':').next().unwrap_or(""),
        };
        let near = match name.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(a)) => {
                a.is_loopback() || a.is_private() || a.is_link_local() || a.is_unspecified()
            }
            Ok(std::net::IpAddr::V6(a)) => {
                a.is_loopback() || a.is_unspecified() || (a.segments()[0] & 0xfe00) == 0xfc00
            }
            Err(_) => name.ends_with(".local") || name.ends_with(".internal"),
        };
        near || crate::api::backstage(name)
    };
    away(url) && !away(page)
}

fn dull(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    DULL.iter().any(|w| l.contains(w))
}

/// Places a page's own code names that end in `/`, where a build that keeps
/// its scripts on a CDN starts their paths.
fn roots(page: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // The page's own tag may carry them too.
    let tag = page.find("<html").map_or("", |i| {
        let t = &page[i..];
        &t[..t.find('>').unwrap_or(t.len())]
    });
    for code in std::iter::once(tag.to_string()).chain(inline(page)) {
        for (i, _) in code.match_indices("https://") {
            let end = code[i..]
                .find(['"', '\'', '`', '|', ' ', ',', '\\', '<'])
                .map_or(code.len(), |e| i + e);
            let u = &code[i..end];
            if u.ends_with('/') && u.len() < 100 && out.len() < 4 && !out.iter().any(|x| x == u) {
                out.push(u.to_string());
            }
        }
    }
    out
}

/// Other pages of the site to read: one app may be built a page at a time.
const PAGES: usize = 12;

/// Pages on the same host that `page` links to, one for each first folder.
fn links(page: &str, at: &str) -> Vec<String> {
    let origin = at.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for part in page.split("href=").skip(1) {
        let Some(q) = part.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            continue;
        };
        let href = part[1..].split(q).next().unwrap_or("");
        let path = match href.strip_prefix(origin.as_str()) {
            Some(p) => p,
            None if href.starts_with('/') && !href.starts_with("//") => href,
            None => continue,
        };
        let path = path.split(['?', '#']).next().unwrap_or("");
        let first = path.split('/').nth(1).unwrap_or("");
        let file = path.rsplit('/').next().unwrap_or("").contains('.');
        let leaves = ["logout", "signout", "sign_out", "log_out"]
            .iter()
            .any(|w| path.contains(w));
        if first.is_empty() || first.starts_with('_') || file || leaves || path.len() > 120 {
            continue;
        }
        if seen.insert(first.to_string()) && out.len() < PAGES {
            out.push(format!("{origin}{path}"));
        }
    }
    out
}

/// Code between the page's own script tags.
fn inline(page: &str) -> Vec<String> {
    let lower = page.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = lower[from..].find("<script") {
        let at = from + i;
        let Some(open) = lower[at..].find('>').map(|j| at + j + 1) else {
            break;
        };
        let Some(end) = lower[open..].find("</script").map(|j| open + j) else {
            break;
        };
        from = end;
        let tag = &lower[at..open];
        let code = page[open..end].trim();
        if !tag.contains(" src=") && !tag.contains("json") && code.len() > 40 {
            out.push(code.to_string());
        }
    }
    out
}

/// `..` and `.` taken out of a URL's path.
fn tidy(url: &str) -> String {
    let url = url.split('#').next().unwrap_or(url);
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.into();
    };
    let (rest, q) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let mut parts: Vec<&str> = Vec::new();
    for p in rest.split('/') {
        match p {
            "." => {}
            ".." if parts.len() > 1 => {
                parts.pop();
            }
            ".." => {}
            p => parts.push(p),
        }
    }
    let out = format!("{scheme}://{}", parts.join("/"));
    match q {
        Some(q) => format!("{out}?{q}"),
        None => out,
    }
}

/// Where a page says its own links start.
fn base_of(page: &str, at: &str) -> String {
    let lower = page.to_ascii_lowercase();
    let href = lower.find("<base ").and_then(|i| {
        let el = &page[i..i + lower[i..].find('>')?];
        let v = &el[el.find("href=")? + 5..];
        let q = v.chars().next()?;
        v.get(1..)?.split(q).next().map(String::from)
    });
    match href {
        Some(h) if !h.is_empty() => scan::resolve(&h, at, at).unwrap_or_else(|| at.into()),
        _ => at.into(),
    }
}

fn dir(url: &str) -> String {
    let u = url.split(['?', '#']).next().unwrap_or(url);
    u[..u.rfind('/').map_or(u.len(), |i| i + 1)].to_string()
}

/// A script to read: the same one at the places it could be, likeliest
/// first, and who said so.
struct Want {
    at: Vec<String>,
    from: String,
}

/// Reads the app at `url`, and `more` scripts of it.
pub async fn crawl(net: Arc<dyn Net>, url: &str, more: &[String]) -> Result<Crawl, String> {
    let (at, page) = scan::page(&net, url).await?;
    let mut c = Crawl {
        url: at.clone(),
        ..Crawl::default()
    };
    for (i, code) in inline(&page).into_iter().enumerate() {
        c.files.push(File {
            url: format!("{at}#inline{i}"),
            body: code,
        });
    }
    let base = base_of(&page, &at);
    let one = |u: String, from: &str| Want {
        at: vec![u],
        from: from.to_string(),
    };
    let roots = roots(&page);
    // A list can name files from where it is itself rather than from the top.
    let beside = |u: String, from: &str| {
        let rest = u.splitn(4, '/').nth(3).unwrap_or("").to_string();
        let near = format!("{}{rest}", dir(from));
        let mut w = one(u, from);
        if !rest.is_empty() && !w.at.contains(&near) {
            w.at.push(near);
        }
        for r in &roots {
            w.at.push(format!("{r}{rest}"));
        }
        let name = rest.rsplit('/').next().unwrap_or("");
        let flat = format!("{}{name}", dir(from));
        if !name.is_empty() && !w.at.contains(&flat) {
            w.at.push(flat);
        }
        w
    };
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let first: Vec<String> = scan::scripts(&page, &base);
    // The folders scripts come from, where a chunk with no folder may be.
    let mut dirs: Vec<String> = Vec::new();
    for u in &first {
        let d = dir(u);
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    let mut queue: VecDeque<Want> = VecDeque::new();
    queue.extend(first.into_iter().map(|u| one(u, "")));
    queue.extend(more.iter().map(|u| one(u.clone(), "")));
    for code in &c.files {
        queue.extend(
            scan::chunks(&code.body, &base, &base)
                .into_iter()
                .map(|u| one(u, "page")),
        );
    }
    // One at a time: these are pages, which cost the site more than files.
    for u in links(&page, &at) {
        let Ok((to, more)) = scan::page(&net, &u).await else {
            continue;
        };
        // A link can lead to somebody else's site.
        if crate::api::owner(crate::api::host(&to)) != crate::api::owner(crate::api::host(&at)) {
            continue;
        }
        let base = base_of(&more, &to);
        for u in scan::scripts(&more, &base) {
            let d = dir(&u);
            if !dirs.contains(&d) {
                dirs.push(d);
            }
            queue.push_back(one(u, ""));
        }
        for (i, code) in inline(&more).into_iter().enumerate() {
            queue.extend(
                scan::chunks(&code, &base, &base)
                    .into_iter()
                    .map(|u| one(u, "page")),
            );
            c.files.push(File {
                url: format!("{to}#inline{i}"),
                body: code,
            });
        }
    }
    let origin = at.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
    let lists: BTreeSet<String> = LISTS.iter().map(|l| format!("{origin}{l}")).collect();
    queue.extend(lists.iter().map(|u| one(u.clone(), "list")));
    c.page = page;
    let mut bytes = 0;
    let mut refused = 0;
    // For a script and a folder it names: how often something was there.
    let mut luck: BTreeMap<(String, String), (usize, usize)> = BTreeMap::new();
    while !queue.is_empty() && c.files.len() < FILES && bytes < BYTES && refused < REFUSED {
        let mut round = Vec::new();
        while round.len() < AT_ONCE
            && let Some(mut w) = queue.pop_front()
        {
            let Some(u) = w.at.first().map(|u| tidy(u)) else {
                continue;
            };
            let k = (w.from.clone(), dir(&u));
            let hopeless = luck
                .get(&k)
                .is_some_and(|(ok, bad)| *ok == 0 && *bad >= HOPELESS);
            if dull(&u) || seen.contains(&u) || aside(&u, &at) {
                continue;
            }
            if hopeless && !w.from.is_empty() {
                w.at.remove(0);
                queue.push_front(w);
                continue;
            }
            seen.insert(u.clone());
            let get = tokio::spawn(scan::get(net.clone(), u));
            round.push((w, get));
        }
        for (mut w, h) in round {
            let Ok((u, r)) = h.await else { continue };
            let k = (w.from.clone(), dir(&u));
            let r = match r {
                Ok(r) => r,
                Err(e) => {
                    c.missed.push((u, e));
                    continue;
                }
            };
            // An object store says 403 for a file it hasn't: that's no refusal.
            let absent = r.status == 403
                && r.body.trim_start().starts_with("<?xml")
                && r.body.contains("<Code>AccessDenied</Code>");
            refused = if matches!(r.status, 403 | 429) && !absent {
                refused + 1
            } else {
                0
            };
            let head = r.body.trim_start();
            if r.status >= 300 || head.starts_with('<') || r.body.len() > FILE_MAX {
                luck.entry(k).or_default().1 += 1;
                w.at.remove(0);
                if !w.at.is_empty() {
                    queue.push_front(w);
                } else if !lists.contains(&u) {
                    c.missed
                        .push((u, format!("{}, {} KB", r.status, r.body.len() / 1024)));
                }
                continue;
            }
            luck.entry(k).or_default().0 += 1;
            bytes += r.body.len();
            let mut next: Vec<Want> = Vec::new();
            if head.starts_with('{')
                && let Some(m) = scan::federated(&r.body, &u)
            {
                next.extend(m.into_iter().map(|(_, n)| one(n, &u)));
            } else {
                next.extend(
                    scan::chunks(&r.body, &base, &u)
                        .into_iter()
                        .map(|n| beside(n, &u)),
                );
            }
            let code = r.body.clone();
            let named = tokio::task::spawn_blocking(move || thumbs_map::chunks(&code))
                .await
                .unwrap_or_default();
            for (public, name) in named {
                let mut places: Vec<String> = Vec::new();
                let mut put = |x: Option<String>| {
                    if let Some(x) = x
                        && !places.contains(&x)
                    {
                        places.push(x);
                    }
                };
                if let Some(p) = &public
                    && !p.is_empty()
                {
                    let full = format!(
                        "{}/{}",
                        p.trim_end_matches('/'),
                        name.trim_start_matches('/')
                    );
                    put(scan::resolve(&full, &base, &u));
                }
                // Beside the runtime, under the page, or where others were.
                put(Some(format!("{}{name}", dir(&u))));
                put(Some(format!("{}{name}", dir(&base))));
                let top = name.split('/').next().unwrap_or("");
                if let Some(i) = u.find(&format!("/{top}/")).filter(|_| name.contains('/')) {
                    put(Some(format!("{}/{name}", &u[..i])));
                }
                for d in &dirs {
                    put(Some(format!("{d}{name}")));
                }
                next.push(Want {
                    at: places,
                    from: format!("{u} runtime"),
                });
            }
            queue.extend(next);
            if !lists.contains(&u) && !head.starts_with('{') {
                c.files.push(File {
                    url: u,
                    body: r.body,
                });
            }
        }
    }
    let site = crate::api::owner(crate::api::host(&c.url));
    strangers(&mut c.files, &site);
    let mut over: BTreeSet<String> = BTreeSet::new();
    for w in queue {
        if let Some(u) = w.at.first().map(|u| tidy(u))
            && !seen.contains(&u)
            && !dull(&u)
        {
            over.insert(u);
        }
    }
    c.missed
        .extend(over.into_iter().map(|u| (u, "over the limit".into())));
    Ok(c)
}

#[cfg(test)]
mod strangers_tests {
    use super::*;

    #[test]
    fn code_on_this_computer_or_a_staging_host_is_not_asked_for() {
        let page = "https://www.example.com/home";
        for u in [
            "http://localhost:3000/core.js",
            "https://localhost:8082/remoteEntry.js",
            "http://127.0.0.1/a.js",
            "http://192.168.1.4/a.js",
            "http://[::1]:80/a.js",
            "http://printer.local/a.js",
            "https://www.staging.example.com/cmp.js",
        ] {
            assert!(aside(u, page), "{u}");
        }
        assert!(!aside("https://cdn.example.com/app.js", page));
        // Mapping an app that runs here asks for its code here.
        assert!(!aside(
            "http://localhost:3000/app.js",
            "http://localhost:3000/"
        ));
    }

    #[test]
    fn only_the_sites_own_code_is_kept() {
        let mut files: Vec<File> = [
            "https://app.example.com/a.js",
            "https://cdn.examplestatic.net/b.js",
            "https://d1.cloudfront.net/1.js",
            "https://d1.cloudfront.net/2.js",
            "https://d1.cloudfront.net/3.js",
            "https://ads.test/x.js",
        ]
        .iter()
        .map(|u| File {
            url: u.to_string(),
            body: String::new(),
        })
        .collect();
        strangers(&mut files, "example.com");
        assert!(files.len() == 5 && !files.iter().any(|f| f.url.contains("ads.test")));

        // A build on a made-up CDN name is kept however few its files.
        let mut files: Vec<File> = (0..20)
            .map(|i| format!("https://www.example.com/{i}.js"))
            .chain([
                "https://d9x.cloudfront.net/app.js".into(),
                "https://ads.test/x.js".into(),
            ])
            .map(|url| File {
                url,
                body: String::new(),
            })
            .collect();
        strangers(&mut files, "example.com");
        assert!(files.iter().any(|f| f.url.contains("cloudfront")));
        assert!(!files.iter().any(|f| f.url.contains("ads.test")));
    }
}

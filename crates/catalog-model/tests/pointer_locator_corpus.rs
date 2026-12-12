//! `Locator` corpus (design/unified-catalog.md §2.7, roadmap PR 7): a positive
//! corpus for every scheme with its normal form, a negative corpus (userinfo,
//! signed URLs, PEM, traversal, hostile characters, non-public hosts, unknown
//! schemes), the server scheme-allowlist comparison, and "errors never echo the
//! secret".

use catalog_model::pointer::{
    Locator, LocatorScheme, CATALOG_ONLY_SCHEMES, LOCATOR_SCHEMES, MAX_LOCATOR_BYTES,
    REFUSED_SERVER_SCHEMES,
};

/// noetl/server `orchestrate-core/src/catalog.rs` `SOURCE_SCHEMES`, copied
/// verbatim at noetl/server@d946ad25 (line 148). Fixture: if the server list
/// changes, this test must be revisited deliberately.
const SERVER_SOURCE_SCHEMES: &[&str] = &[
    "noetl",
    "gs",
    "s3",
    "az",
    "minio+http",
    "minio+https",
    "https",
    "http",
    "db",
    "ehdb",
    "file",
];

fn ok(s: &str) -> Locator {
    Locator::parse(s).unwrap_or_else(|e| panic!("{s:?} should parse: {e}"))
}

#[test]
fn server_scheme_allowlist_mapping() {
    assert_eq!(
        SERVER_SOURCE_SCHEMES,
        catalog_model::ids::SOURCE_SCHEMES,
        "the model's copy of the server list drifted from the fixture"
    );
    let refused: Vec<&str> = REFUSED_SERVER_SCHEMES.iter().map(|(s, _)| *s).collect();
    let added: Vec<&str> = CATALOG_ONLY_SCHEMES.iter().map(|(s, _)| *s).collect();
    for s in SERVER_SOURCE_SCHEMES {
        assert!(
            LOCATOR_SCHEMES.contains(s) ^ refused.contains(s),
            "server scheme {s} must be either accepted or documented as refused"
        );
    }
    for s in LOCATOR_SCHEMES {
        assert!(
            SERVER_SOURCE_SCHEMES.contains(s) ^ added.contains(s),
            "locator scheme {s} must be either a server scheme or documented as catalog-only"
        );
    }
    let mut want_added = added.clone();
    want_added.sort();
    assert_eq!(want_added, ["iceberg", "nats", "r2"]);
    assert_eq!(refused, ["http"]);
    for r in &refused {
        let e = Locator::parse(&format!("{r}://example.com/x")).unwrap_err();
        assert!(e.to_string().contains("plaintext"), "{e}");
    }
}

/// `(input, canonical, scheme)`.
const POSITIVE: &[(&str, &str, LocatorScheme)] = &[
    (
        "noetl://acme/sales/datasets/orders/2024",
        "noetl://acme/sales/datasets/orders/2024",
        LocatorScheme::Noetl,
    ),
    (
        "NOETL://default/default/results/123/step_a/0/0/1@final",
        "noetl://default/default/results/123/step_a/0/0/1@final",
        LocatorScheme::Noetl,
    ),
    (
        "noetl://acme/ml/models/churn@sha256-abc",
        "noetl://acme/ml/models/churn@sha256-abc",
        LocatorScheme::Noetl,
    ),
    (
        "gs://my-bucket/pb/a.yaml",
        "gs://my-bucket/pb/a.yaml",
        LocatorScheme::Gs,
    ),
    (
        "gs://my.dotted.bucket/date=2024-01-01/part-0.parquet",
        "gs://my.dotted.bucket/date=2024-01-01/part-0.parquet",
        LocatorScheme::Gs,
    ),
    ("Gs://bkt/prefix/", "gs://bkt/prefix/", LocatorScheme::Gs),
    ("s3://my-bucket/k", "s3://my-bucket/k", LocatorScheme::S3),
    (
        "s3://data.lake/raw/a%c3%a9.csv",
        "s3://data.lake/raw/a%C3%A9.csv",
        LocatorScheme::S3,
    ),
    (
        "s3://bkt/with%20space/a@b:c,d+e!f",
        "s3://bkt/with%20space/a@b:c,d+e!f",
        LocatorScheme::S3,
    ),
    (
        "az://container-1/blob/x.json",
        "az://container-1/blob/x.json",
        LocatorScheme::Az,
    ),
    (
        "minio+http://minio:9000/pb/a/b.yaml",
        "minio+http://minio:9000/pb/a/b.yaml",
        LocatorScheme::MinioHttp,
    ),
    (
        "MINIO+HTTP://MinIO:80/pb/k",
        "minio+http://minio/pb/k",
        LocatorScheme::MinioHttp,
    ),
    (
        "minio+https://10.0.0.5:443/pb/k",
        "minio+https://10.0.0.5/pb/k",
        LocatorScheme::MinioHttp,
    ),
    (
        "minio+http://localhost:9000/dev/k",
        "minio+http://localhost:9000/dev/k",
        LocatorScheme::MinioHttp,
    ),
    (
        "r2://my-r2-bucket/obj/key",
        "r2://my-r2-bucket/obj/key",
        LocatorScheme::R2,
    ),
    (
        "https://Data.Example.COM:443/p.yaml",
        "https://data.example.com/p.yaml",
        LocatorScheme::Https,
    ),
    (
        "https://data.example.com",
        "https://data.example.com/",
        LocatorScheme::Https,
    ),
    (
        "https://data.example.com:8443/a/b/?format=csv&x=1",
        "https://data.example.com:8443/a/b/?format=csv&x=1",
        LocatorScheme::Https,
    ),
    (
        "https://8.8.8.8/x",
        "https://8.8.8.8/x",
        LocatorScheme::Https,
    ),
    (
        "https://[2606:4700:4700:0:0:0:0:1111]/x",
        "https://[2606:4700:4700::1111]/x",
        LocatorScheme::Https,
    ),
    (
        "https://xn--bcher-kva.de/x",
        "https://xn--bcher-kva.de/x",
        LocatorScheme::Https,
    ),
    (
        "db://pg_alias/public.orders",
        "db://pg_alias/public.orders",
        LocatorScheme::Db,
    ),
    (
        "db://adiona_actor/Sales.Orders_2024",
        "db://adiona_actor/Sales.Orders_2024",
        LocatorScheme::Db,
    ),
    (
        "ehdb://catalog/42",
        "ehdb://catalog/42",
        LocatorScheme::Ehdb,
    ),
    (
        "ehdb://d9/objects/abc",
        "ehdb://d9/objects/abc",
        LocatorScheme::Ehdb,
    ),
    (
        "file:///tmp/a.parquet",
        "file:///tmp/a.parquet",
        LocatorScheme::File,
    ),
    ("file:///data/", "file:///data/", LocatorScheme::File),
    (
        "iceberg://prod/sales.raw/orders",
        "iceberg://prod/sales.raw/orders",
        LocatorScheme::Iceberg,
    ),
    (
        "nats://results/exec-1/step-a",
        "nats://results/exec-1/step-a",
        LocatorScheme::Nats,
    ),
];

#[test]
fn positive_corpus_normalizes_and_round_trips() {
    let mut seen = std::collections::BTreeSet::new();
    for (input, canonical, scheme) in POSITIVE {
        let l = ok(input);
        assert_eq!(l.as_str(), *canonical, "{input}");
        assert_eq!(l.scheme(), *scheme, "{input}");
        assert_eq!(l.to_string(), *canonical);
        assert_eq!(ok(canonical), l, "parse(display(x)) == x for {input}");
        assert_eq!(ok(&l.to_string()).to_string(), l.to_string());
        assert_eq!(l.uri_hash().len(), 64);
        assert_eq!(l.normalized_key(), *canonical);
        seen.insert(*scheme);
    }
    assert_eq!(
        seen.len(),
        12,
        "every LocatorScheme variant has a positive case"
    );
}

#[test]
fn accessors() {
    let l = ok("db://pg_alias/public.orders");
    let (a, s, t) = l.db_table().unwrap();
    assert_eq!((a.as_str(), s, t), ("pg_alias", "public", "orders"));
    let l = ok("iceberg://prod/sales.raw/orders");
    assert_eq!(l.iceberg_table(), Some(("prod", "sales.raw", "orders")));
    let l = ok("nats://results/exec-1/step-a");
    assert_eq!(
        (l.bucket(), l.key()),
        (Some("results"), Some("exec-1/step-a"))
    );
    let l = ok("minio+https://Minio.svc:9000/pb/k");
    assert_eq!(l.host(), Some("minio.svc"));
    assert_eq!(l.minio_tls(), Some(true));
    assert_eq!(l.scheme_str(), "minio+https");
    let l = ok("noetl://acme/ml/models/a/b@v2");
    assert_eq!(
        l.noetl_parts(),
        Some(("acme", "ml", "models", "a/b", Some("v2")))
    );
    assert!(ok("file:///tmp/x").is_dev_only());
    assert!(!ok("s3://bkt/x").is_dev_only());
    assert_eq!(ok("ehdb://d9/x").ehdb_namespace(), Some("d9"));
}

#[test]
fn equal_spellings_share_one_uri_hash() {
    let a = ok("HTTPS://DATA.example.com:443/x?y=%c3%a9");
    let b = ok("https://data.example.com/x?y=%C3%A9");
    assert_eq!(a, b);
    assert_eq!(a.uri_hash(), b.uri_hash());
    assert_ne!(ok("s3://bkt/x").uri_hash(), ok("gs://bkt/x").uri_hash());
}

/// `(input, substring of the reason)`.
const NEGATIVE: &[(&str, &str)] = &[
    // -- userinfo (every scheme, encoded forms) --
    ("s3://user:pw@bkt/k", "userinfo"),
    ("gs://user@bkt/k", "userinfo"),
    ("https://user:pass@data.example.com/x", "userinfo"),
    ("https://user%40data.example.com/x", "userinfo"),
    ("https://user%3Apw%40data.example.com/x", "userinfo"),
    ("minio+http://ak:sk@minio:9000/b/k", "userinfo"),
    ("noetl://user:pw@acme/p/datasets/x", "userinfo"),
    ("noetl://user@acme/p/datasets/x", "userinfo"),
    ("db://user:pw@alias/s.t", "userinfo"),
    ("nats://user:pw@bucket/k", "userinfo"),
    ("az://acct:key@container/blob", "userinfo"),
    // -- signed URLs --
    (
        "https://bkt.s3.amazonaws.com/k?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIA%2F20240101&X-Amz-Signature=abc",
        "signed-URL",
    ),
    ("https://bkt.s3.amazonaws.com/k?x-amz-signature=abc", "signed-URL"),
    ("https://bkt.s3.amazonaws.com/k?X-Amz-Security-Token=abc", "signed-URL"),
    (
        "https://bkt.s3.amazonaws.com/k?AWSAccessKeyId=AKIA&Expires=1&Signature=abc",
        "signed-URL",
    ),
    (
        "https://storage.googleapis.com/b/o?X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Credential=sa&X-Goog-Signature=ab",
        "signed-URL",
    ),
    (
        "https://acct.blob.core.windows.net/c/b?sv=2022-11-02&ss=b&sp=r&se=2030-01-01&sig=abc%3D",
        "credential-bearing",
    ),
    ("https://acct.blob.core.windows.net/c/b?sv=2022-11-02", "credential-bearing"),
    (
        "https://acct.r2.cloudflarestorage.com/b/k?X-Amz-Signature=abc",
        "signed-URL",
    ),
    ("https://api.example.com/x?token=abc", "credential-bearing"),
    ("https://api.example.com/x?Token=abc", "credential-bearing"),
    ("https://api.example.com/x?sig=abc", "credential-bearing"),
    ("https://api.example.com/x?access_token=abc", "credential-bearing"),
    ("https://api.example.com/x?api_key=abc", "credential-bearing"),
    ("https://api.example.com/x?APIKEY=abc", "credential-bearing"),
    ("https://api.example.com/x?key=AIzaSy", "credential-bearing"),
    ("https://api.example.com/x?password=abc", "credential-bearing"),
    ("https://api.example.com/x?client_secret=abc", "credential-bearing"),
    ("https://api.example.com/x?a=1&secret=abc", "credential-bearing"),
    ("https://api.example.com/x?%74oken=abc", "credential-bearing"),
    ("https://api.example.com/x?%2574oken=abc", "credential-bearing"),
    ("https://api.example.com/x?X%2DAmz%2DSignature=abc", "signed-URL"),
    ("s3://bkt/k?X-Amz-Signature=abc", "signed-URL"),
    ("s3://bkt/k;X-Amz-Signature=abc", "signed-URL"),
    ("gs://bkt/token=abc/part-0", "credential-bearing"),
    ("s3://bkt/x/password=hunter2", "credential-bearing"),
    // Keys outside the exact list: `-`→`_` folding, `…token`/`…secret`/
    // `…password`/`…passwd`/`…signature` suffixes, `authorization`/`auth`/`jwt`.
    (
        "https://gitlab.com/api/v4/projects?private_token=glpat-abc",
        "credential-bearing",
    ),
    ("https://api.example.com/x?api_token=abc", "credential-bearing"),
    ("https://api.example.com/x?sas_token=abc", "credential-bearing"),
    ("https://api.example.com/x?oauth_token=abc", "credential-bearing"),
    ("https://api.example.com/x?x-auth-token=abc", "credential-bearing"),
    ("https://api.example.com/x?access-token=abc", "credential-bearing"),
    ("https://api.example.com/x?accesstoken=abc", "credential-bearing"),
    ("https://api.example.com/x?Access-Token=abc", "credential-bearing"),
    ("https://api.example.com/x?client-secret=abc", "credential-bearing"),
    ("https://api.example.com/x?db_password=abc", "credential-bearing"),
    ("https://api.example.com/x?db-passwd=abc", "credential-bearing"),
    ("https://api.example.com/x?url_signature=abc", "credential-bearing"),
    ("https://api.example.com/x?authorization=abc", "credential-bearing"),
    ("https://api.example.com/x?auth=abc", "credential-bearing"),
    ("https://api.example.com/x?jwt=abc", "credential-bearing"),
    ("https://api.example.com/x?%70rivate_token=abc", "credential-bearing"),
    ("gs://bkt/private_token=abc/part-0", "credential-bearing"),
    ("s3://bkt/x/client-secret=abc", "credential-bearing"),
    ("s3://bkt/x/auth=abc", "credential-bearing"),
    // -- PEM / JWT --
    ("s3://bkt/-----BEGIN-RSA-PRIVATE-KEY-----", "PEM"),
    ("s3://bkt/x%20-----BEGIN%20CERTIFICATE", "PEM"),
    ("s3://bkt/PRIVATE%20KEY", "PEM"),
    ("https://data.example.com/-----begin", "PEM"),
    (
        "https://data.example.com/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz",
        "JWT",
    ),
    // -- traversal --
    ("s3://bkt/a/../b", "'..'"),
    ("s3://bkt/./b", "'..'"),
    ("s3://bkt/a/..", "'..'"),
    ("https://data.example.com/a/../../etc/passwd", "'..'"),
    ("file:///../etc/passwd", "'..'"),
    ("file:///tmp/./x", "'..'"),
    ("noetl://acme/p/datasets/../x", "'..'"),
    ("noetl://../p/datasets/x", "tenant"),
    ("s3://bkt/a/%2e%2e/b", "unreserved"),
    ("s3://bkt/a/%2E%2E/b", "unreserved"),
    ("s3://bkt/a%2fb", "path separator"),
    ("s3://bkt/a%5Cb", "path separator"),
    ("s3://bkt/a%252e%252e/b", "double"),
    ("s3://bkt/a//b", "empty segment"),
    ("https://data.example.com//x", "empty segment"),
    ("file://tmp/x", "absolute path"),
    ("file:///", "empty"),
    // -- hostile characters --
    ("s3://bkt/a b", "whitespace"),
    (" s3://bkt/a", "whitespace"),
    ("s3://bkt/a\t", "control"),
    ("s3://bkt/a\n", "control"),
    ("s3://bkt/a\0", "NUL"),
    ("s3://bkt/a\\b", "backslash"),
    ("s3://bkt/a\u{200B}b", "format"),
    ("s3://bkt/a\u{202E}b", "format"),
    ("s3://bkt/\u{e9}", "non-ASCII"),
    ("https://d\u{430}ta.example.com/x", "non-ASCII"),
    ("s3://bkt/a%0Ab", "control"),
    ("s3://bkt/a%00b", "control"),
    ("s3://bkt/a%zz", "malformed"),
    ("s3://bkt/a%4", "malformed"),
    ("s3://bkt/a\"b", "outside the URI set"),
    ("s3://bkt/a<b>", "outside the URI set"),
    ("s3://bkt/a#frag", "fragment"),
    ("gs://bkt/pb/a.yaml#sha256:0123", "fragment"),
    // -- non-public https hosts --
    ("https://127.0.0.1/x", "non-public"),
    ("https://10.1.2.3/x", "non-public"),
    ("https://172.16.0.1/x", "non-public"),
    ("https://172.31.255.255/x", "non-public"),
    ("https://192.168.1.1/x", "non-public"),
    ("https://169.254.169.254/latest/meta-data", "non-public"),
    ("https://100.64.0.1/x", "non-public"),
    ("https://0.0.0.0/x", "non-public"),
    ("https://255.255.255.255/x", "non-public"),
    ("https://224.0.0.1/x", "non-public"),
    ("https://[::1]/x", "non-public"),
    ("https://[::]/x", "non-public"),
    ("https://[fc00::1]/x", "non-public"),
    ("https://[fd12:3456::1]/x", "non-public"),
    ("https://[fe80::1]/x", "non-public"),
    ("https://[::ffff:127.0.0.1]/x", "non-public"),
    ("https://[::ffff:8.8.8.8]/x", "non-public"),
    ("https://[::ffff:a9fe:a9fe]/x", "non-public"),
    ("https://[64:ff9b::7f00:1]/x", "non-public"),
    ("https://[2002:7f00:1::]/x", "non-public"),
    ("https://[fd00:ec2::254]/x", "non-public"),
    ("https://168.63.129.16/machine?comp=goalstate", "non-public"),
    ("https://[3fff::1]/x", "non-public"),
    ("https://[3fff:fff:ffff::1]/x", "non-public"),
    ("https://[2001:2::1]/x", "non-public"),
    ("https://[2001:10::1]/x", "non-public"),
    ("https://[2001:1f:ffff::1]/x", "non-public"),
    ("https://[5f00::1]/x", "non-public"),
    ("https://[fe80::1%25eth0]/x", "double"),
    ("https://2130706433/x", "dotted-quad"),
    ("https://0x7f.0.0.1/x", "dotted-quad"),
    ("https://0x7f000001/x", "dotted-quad"),
    ("https://0177.0.0.1/x", "dotted-quad"),
    ("https://127.1/x", "dotted-quad"),
    ("https://017700000001/x", "dotted-quad"),
    ("https://localhost/x", "single-label"),
    ("https://localhost:8443/x", "single-label"),
    ("https://LOCALHOST/x", "single-label"),
    ("https://api.localhost/x", "special-use"),
    ("https://metadata.google.internal/computeMetadata/v1/", "special-use"),
    ("https://db.internal/x", "special-use"),
    ("https://minio.default.svc.cluster.local/x", "special-use"),
    ("https://router.home.arpa/x", "special-use"),
    ("https://intranet/x", "single-label"),
    ("https://data.example.com./x", "trailing dot"),
    ("https://-bad.example.com/x", "DNS name"),
    ("https://under_score.example.com/x", "DNS name"),
    ("https://data.example.com:0/x", "out of range"),
    ("https://data.example.com:65536/x", "out of range"),
    ("https://data.example.com:http/x", "non-numeric"),
    ("https://data.example.com:/x", "empty port"),
    ("https://data.example.com:0443/x", "leading zero"),
    ("https:///x", "no host"),
    ("https://data.example.com/x?", "empty query"),
    ("https://data.example.com/x?=1", "without a key"),
    ("https://[::1/x", "unterminated"),
    ("https://[zz::1]/x", "IPv6"),
    // -- minio: in-cluster, but never metadata/link-local --
    ("minio+http://169.254.169.254/b/k", "metadata"),
    ("minio+http://0.0.0.0:9000/b/k", "unspecified"),
    ("minio+http://100.100.100.200/b/k", "metadata"),
    ("minio+http://metadata.google.internal/b/k", "metadata"),
    ("minio+http://168.63.129.16/b/k", "metadata"),
    ("minio+https://168.63.129.16:9000/b/k", "metadata"),
    ("minio+http://instance-data.ec2.internal/b/k", "metadata"),
    ("minio+http://instance-data.us-east-1.compute.internal/b/k", "metadata"),
    ("minio+http://metadata.cluster.internal:9000/b/k", "metadata"),
    ("minio+http://instance-data/b/k", "metadata"),
    ("minio+http://[fe80::1]:9000/b/k", "link-local"),
    ("minio+http://[::ffff:169.254.169.254]/bkt/k", "link-local"),
    ("minio+http://minio:9000/bkt", "<bucket>/<key>"),
    ("minio+http://minio:9000", "<bucket>/<key>"),
    // -- unknown / refused schemes --
    ("http://data.example.com/x", "plaintext"),
    ("HTTP://data.example.com/x", "plaintext"),
    ("ftp://h/x", "allowlist"),
    ("javascript://alert(1)", "allowlist"),
    ("data://text/plain,abc", "allowlist"),
    ("gopher://h/x", "allowlist"),
    ("hdfs://nn/x", "allowlist"),
    ("s3a://bkt/k", "allowlist"),
    ("javascript:alert(1)", "no '<scheme>://'"),
    ("/abs/path", "no '<scheme>://'"),
    ("bkt/key", "no '<scheme>://'"),
    ("", "empty"),
    // -- empty / malformed authorities and buckets --
    ("gs://", "GCS"),
    ("gs://bkt", "<bucket>/<key>"),
    ("gs:///k", "GCS"),
    ("gs://bkt/", "empty object key"),
    ("s3://BKT/k", "S3"),
    ("s3://b/k", "S3"),
    ("s3://bk..t/k", "S3"),
    ("s3://192.168.1.1/k", "S3"),
    ("s3://-bkt/k", "S3"),
    ("s3://bkt-/k", "S3"),
    ("s3://xn--bkt/k", "S3"),
    ("s3://bkt_x/k", "S3"),
    ("s3://bkt/k?versionId=3", "query"),
    ("gs://goog-bkt/k", "GCS"),
    ("gs://my-google-bkt/k", "GCS"),
    ("az://c/k", "Azure"),
    ("az://con--tainer/k", "Azure"),
    ("r2://my.bucket/k", "R2"),
    ("nats://localhost:4222", "NATS server"),
    ("nats://bucket", "<bucket>/<key>"),
    ("nats://bu.cket/k", "NATS"),
    ("db://pg_alias/s.t?path=a", "query"),
    ("db://pg_alias/orders", "<schema>.<table>"),
    ("db://pg_alias/s.t.u", "identifier"),
    ("db://pg_alias/1s.t", "identifier"),
    ("db://pg_alias/s.t-x", "identifier"),
    ("db:///s.t", "credential alias"),
    ("db://al%20ias/s.t", "credential alias"),
    ("ehdb://catalog/0", "positive"),
    ("ehdb://catalog/042", "positive"),
    ("ehdb://catalog/x", "positive"),
    ("ehdb://catalog/99999999999999999999", "positive"),
    ("ehdb://Catalog/1", "namespace"),
    ("ehdb://catalog", "<namespace>/<key>"),
    ("iceberg://prod/orders", "<catalog>/<namespace>/<table>"),
    ("iceberg://prod/a..b/orders", "namespace"),
    ("iceberg://prod/ns/orders/extra", "<catalog>/<namespace>/<table>"),
    ("noetl://acme/p/events/x", "kind"),
    ("noetl://acme/p/plugins/x@1", "kind"),
    ("noetl://ni-0123456789abcdef0123456789abcdef/a/b@2", "kind"),
    ("noetl://acme/p/datasets", "needs noetl://"),
    ("noetl://acme/p/datasets/", "empty"),
    ("noetl://acme/p/datasets/x@", "version"),
    ("noetl://acme/p/datasets/x@v/1", "version suffix"),
    ("noetl://acme/p/datasets/a@b/c@v1", "more than one"),
    ("noetl://ac%41me/p/datasets/x", "unreserved"),
    ("noetl://acme/p/datasets/x@v1:2", "version"),
];

#[test]
fn negative_corpus_is_refused_with_the_named_rule() {
    for (input, rule) in NEGATIVE {
        let e = match Locator::parse(input) {
            Ok(l) => panic!("{input:?} should be refused, parsed as {l}"),
            Err(e) => e.to_string(),
        };
        assert!(e.starts_with("invalid locator: "), "{input:?}: {e}");
        assert!(
            e.contains(rule),
            "{input:?}: expected the reason to mention {rule:?}, got {e:?}"
        );
    }
}

#[test]
fn overlong_is_refused_and_the_bound_is_inclusive() {
    let prefix = "s3://bkt/";
    let fits = format!("{prefix}{}", "a".repeat(MAX_LOCATOR_BYTES - prefix.len()));
    assert_eq!(fits.len(), MAX_LOCATOR_BYTES);
    ok(&fits);
    let over = format!("{fits}a");
    let e = Locator::parse(&over).unwrap_err().to_string();
    assert!(e.contains("longer than 2048"), "{e}");
}

/// Secrets planted in refused locators; none may appear in the error.
#[test]
fn errors_never_echo_the_secret() {
    let secret = "SuperSecretValue123";
    let cases = [
        format!("s3://admin:{secret}@bkt/k"),
        format!("https://admin:{secret}@data.example.com/x"),
        format!("https://data.example.com/x?token={secret}"),
        format!("https://data.example.com/x?X-Amz-Signature={secret}"),
        format!("https://data.example.com/x?sig={secret}&sv=1"),
        format!("s3://bkt/-----BEGIN PRIVATE KEY-----{secret}"),
        format!("s3://bkt/-----BEGIN-PRIVATE-KEY-----{secret}"),
        format!("ftp://{secret}/x"),
        format!("{secret}://x/y"),
        format!("https://{secret}/x"),
        format!("https://127.0.0.1/{secret}?a=1"),
        format!("gs://bkt/password={secret}"),
        format!("s3://bkt/{secret}\n"),
        format!("s3://bkt/{secret}#frag"),
        format!("db://{secret}:pw@alias/s.t"),
        format!("noetl://t/p/datasets/{secret}@v 1"),
        format!(
            "{}{secret}",
            "s3://bkt/".to_string() + &"a".repeat(MAX_LOCATOR_BYTES)
        ),
    ];
    for c in &cases {
        let e = Locator::parse(c).expect_err(c).to_string();
        assert!(!e.contains(secret), "error echoes the secret: {e}");
        assert!(!e.contains("admin"), "error echoes userinfo: {e}");
    }
}

#[test]
fn serde_is_the_canonical_string_and_refuses_invalid() {
    let l = ok("S3://bkt/k");
    assert_eq!(serde_json::to_string(&l).unwrap(), "\"s3://bkt/k\"");
    let back: Locator = serde_json::from_str("\"s3://bkt/k\"").unwrap();
    assert_eq!(back, l);
    for bad in [
        "\"s3://u:p@bkt/k\"",
        "\"http://data.example.com/x\"",
        "\"https://169.254.169.254/\"",
        "\"s3://bkt/../k\"",
        "42",
        "{\"scheme\":\"s3\"}",
    ] {
        assert!(serde_json::from_str::<Locator>(bad).is_err(), "{bad}");
    }
    let e = serde_json::from_str::<Locator>("\"https://data.example.com/?token=SECRETX\"")
        .unwrap_err()
        .to_string();
    assert!(!e.contains("SECRETX"), "{e}");
}

#[test]
fn server_accepted_sources_that_a_pointer_refuses_are_deliberate() {
    // From the server's own positive test (orchestrate-core catalog.rs ~line 884).
    for (s, why) in [
        ("az://c/k", "Azure"),
        ("db://pg_alias/s.t?path=a", "query"),
        ("https://h/p.yaml", "single-label"),
        ("noetl://ni-0123456789abcdef0123456789abcdef/a/b@2", "kind"),
    ] {
        let e = Locator::parse(s).unwrap_err().to_string();
        assert!(e.contains(why), "{s}: {e}");
    }
    for s in [
        "s3://b-k/k",
        "minio+http://host:9000/bkt/k",
        "ehdb://catalog/42",
        "file:///tmp/a.yaml",
    ] {
        ok(s);
    }
}

/// Neighbours of the new host refusals stay accepted, so the new ranges are
/// exactly as wide as documented.
#[test]
fn host_deny_list_boundaries() {
    for s in [
        "https://168.63.129.17/x",
        "https://[3fff:1000::1]/x",
        "https://[2001:3::1]/x",
        "https://[2001:20::1]/x",
        "https://[5f01::1]/x",
        "https://[2001:4860::8888]/x",
        "minio+http://minio.ns.svc.cluster.internal:9000/b/k",
        "minio+http://data.internal/b/k",
        "minio+http://10.0.0.5:9000/b/k",
    ] {
        ok(s);
    }
}

/// Neighbours of the broadened credential-key rule stay accepted.
#[test]
fn credential_key_rule_neighbours_are_accepted() {
    for s in [
        "https://api.example.com/x?token_type=bearer_name",
        "https://api.example.com/x?author=alice",
        "https://api.example.com/x?page=2&tokens_count=3",
        "gs://bkt/date=2024-01-01/part-0.parquet",
        "gs://bkt/author=alice/part-0.parquet",
    ] {
        ok(s);
    }
}

/// `iceberg` is accepted by plain `Locator::parse`, labelled ASSUMPTION (§9),
/// with no feature or opt-in gate. Gating it is an owner decision (design §2.7
/// PR 7 notes); this pin makes that change visible.
#[test]
fn iceberg_is_accepted_ungated_as_an_assumption() {
    let l = ok("iceberg://prod/sales.raw/orders");
    assert_eq!(l.scheme(), LocatorScheme::Iceberg);
    assert!(catalog_model::pointer::CATALOG_ONLY_SCHEMES
        .iter()
        .any(|(s, why)| *s == "iceberg" && why.contains("ASSUMPTION")));
}

/// Left to the PR 20 publish-time scan (design §2.7 PR 7 notes): vendor token
/// prefixes in a path segment or a query **value** are not refused by the
/// shape check. If this starts failing, update the docs and the design note.
#[test]
fn known_token_prefixes_in_values_are_left_to_the_publish_scan() {
    for s in [
        "https://h.example.com/p?x=ghp_0123456789abcdefghijABCDEFGHIJ012345",
        "https://h.example.com/p?x=glpat-0123456789abcdefghij",
        "s3://bkt/github_pat_11ABCDEFG0123456789_abcdefghij",
        "s3://bkt/AKIAIOSFODNN7EXAMPLE",
        "s3://bkt/xoxb-123456789012-abcdefghij",
    ] {
        ok(s);
    }
}

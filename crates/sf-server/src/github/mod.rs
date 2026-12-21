//! GitHub App HTTP client and JWT signing.

/// GitHub REST and OAuth client.
pub mod client;
/// Polling GitHub repository events for goal schedules.
pub(crate) mod events;
/// GitHub issue creation and comments from goal tools.
pub(crate) mod issues;
/// GitHub App JWT signing.
pub mod jwt;
/// Pull request opening, reconciliation and polling.
pub(crate) mod pull_requests;
/// GitHub host rules, secret delivery and commit identity.
pub(crate) mod rules;
/// In-memory installation token cache.
pub(crate) mod tokens;

#[cfg(test)]
pub(crate) mod fake;

#[cfg(test)]
pub(crate) const TEST_PRIVATE_KEY_PEM: &str = r#"-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEAiA1/wvWkzhtBXqL1h2knITRjVK4ppuuI4qN6e8xPZmOOUEVV
bZr5AIaVMTdM5CeYkBZyiDVB9R/BZABjPoLCWoUT7Wp+mhfUatn8sAenJrh1UfYk
IauR2Ak45bQzTsgB/tqZSdqnV3+gMUZQxB5sL9uri+AeB9ofHsv5E43M++5cZ3cb
7sRIPfKZD+9rufDxadNAxtTlNPHtWMYZT66ssPEg2rIlZ43Exn6tfLW4QEddQRY6
YO2kxy3Trp+oifelQercFNzjN1hMAuiclKykuOyHkYOUllYjCuEBPVCxtFXLVp/S
im6pjWhfrT5W5erbea8rWd3YaxS8UhrriAMfqwIDAQABAoIBADxfkSRYkSuM2LNA
KShPtzd64eE/7+fMeU/pL38kKM/MuehQ/BnJPVnIXwgZ/Br6ny7BZ02eJIi78LuJ
mICy0cANccxXB5slm/NWjFUo8Dm0fQtD6MCwO+XcIc1864+4HXqUUpV9W+juD44O
H+UHgwaxuiw15d2iI1EtPng44o+gjtu8UWscoGi2fHzgmydXVJ4IRFbpiSHjaT0Y
W4EIgPF1TEkYESAG7/BBfELixE1Jy+bz3Gf83ORjRMCCp2rFkNe+9VaUV199bXWH
vRd868JOejOAzQfx9jngDROD7vgIPF8KpghQtmSUjUnLlaRNWoA3oFkhs45mFqFJ
LocxKAECgYEAv5/xkTqaLc/E5TxJ6ggZZkUwRwkUZvvToXnRzm32sH4c5iZDjSh5
li6tIO36ro3gIK/UOncGhelsAHfspEV3UvHt1qlXL3ypDbM5IRtrpKpcJlSuZgc/
lTHVbYGymVAciEQ/F8BOqHfG6z0haG+PyC7r+WmodZtMXQePMKDk6gECgYEAtcJD
z4u9+aMpsgleWGkXnCNO9Zf0SaiSw4NAV6+qn3QklSPn/+N1t1daSRunGR5k1O97
5E9Md5GcxfVw+r+E4n0zZQn5PyXXbZvIdXod0EzeDOPvLipA1zqBmGJv9wMRB7Z3
/pjXSaj/QezN5+WB5+GELi6DejnXON03zowQ0asCgYAbep4zi0nMw/yiOtEGpH6v
8cAIj77DPd2NTGDPz2kOyibuwhHxzhoRdUQScs399g5r4Yr3j1X6Ig0AzDG9JNEF
rffDTqlX//JmKotIuhvnkx5/yKjxrJxrkqfeejjYT2qoB9FcYJFnCzYVScDerxDZ
ThE8xPAJXWnH9WuNN6VcAQKBgQCU1VOzwuk4XvxIllVULhIwP9VrVBesrUYopPRu
GSGtWmyOV42lQvvkurnqvaMR9Yp5tvULWkfybSEkFLyEB4nn8L/CD+2yYOlMDtGS
KQH6zMbTZV44vk7EL1tpjcnDShaK60bNCxjXb3Q95owhRRUf7NHRAzOURYLQRI1r
K9Sl6wKBgDAKA9umxwzIhK96LjKvi2wdZ3UZQpVBSgLd2FtrWCV2Jm0CnzORG9gu
dWUsak6nSUKQctpLqJLvmkOSntcFYsOFsSlMmJuNYvRs7WImRV2Sprp3QuWjztm4
pKqnvHbzoHPJJnUL+SyAwhslJBzL1X63fRwU0AMe1YFR1l+tRen7
-----END RSA PRIVATE KEY-----
"#;

#[cfg(test)]
pub(crate) const TEST_PUBLIC_KEY_DER_HEX: &str = "3082010a0282010100880d7fc2f5a4ce1b415ea2f587692721346354ae29a6eb88e2a37a7bcc4f66638e5045556d9af900869531374ce42798901672883541f51fc16400633e82c25a8513ed6a7e9a17d46ad9fcb007a726b87551f62421ab91d80938e5b4334ec801feda9949daa7577fa0314650c41e6c2fdbab8be01e07da1f1ecbf9138dccfbee5c67771beec4483df2990fef6bb9f0f169d340c6d4e534f1ed58c6194faeacb0f120dab225678dc4c67ead7cb5b840475d41163a60eda4c72dd3ae9fa889f7a541eadc14dce337584c02e89c94aca4b8ec879183949656230ae1013d50b1b455cb569fd28a6ea98d685fad3e56e5eadb79af2b59ddd86b14bc521aeb88031fab0203010001";

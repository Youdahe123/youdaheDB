use super::*;

// RFC 7677 section 3
const C_NONCE: &str = "rOprNGfwEbeRWgbNEkqO";
const S_NONCE: &str = "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
const C_FIRST: &str = "n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
const S_FIRST: &str =
    "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
const C_FINAL: &str = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
                       p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
const S_FINAL: &str = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";

fn pencil() -> Verifier {
    Verifier::from_password(
        "pencil",
        &base64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap(),
        4096,
    )
}

fn server(client_first: &str) -> Result<(ServerSession, String), AuthError> {
    ServerSession::start(client_first, |_| (pencil(), true), S_NONCE)
}

#[test]
fn rfc7677_both_sides() {
    let mut client = ClientSession::new("user", "pencil", C_NONCE).unwrap();
    assert_eq!(client.first(), C_FIRST);
    let (session, first) = server(C_FIRST).unwrap();
    assert_eq!(session.user(), "user");
    assert_eq!(first, S_FIRST);
    assert_eq!(client.respond(S_FIRST).unwrap(), C_FINAL);
    assert_eq!(session.finish(C_FINAL).unwrap(), S_FINAL);
    client.verify(S_FINAL).unwrap();
}

#[test]
fn wrong_password_and_unknown_user_fail_the_same_way() {
    let mut client = ClientSession::new("user", "pencils", C_NONCE).unwrap();
    let (session, first) = server(&client.first()).unwrap();
    let fin = client.respond(&first).unwrap();
    assert_eq!(
        session.finish(&fin),
        Err(AuthError("authentication failed"))
    );

    // unknown: right password even, but known = false
    let mut client = ClientSession::new("user", "pencil", C_NONCE).unwrap();
    let (session, first) =
        ServerSession::start(&client.first(), |_| (pencil(), false), S_NONCE).unwrap();
    let fin = client.respond(&first).unwrap();
    assert_eq!(
        session.finish(&fin),
        Err(AuthError("authentication failed"))
    );
}

#[test]
fn tampered_client_final_fails() {
    let good = C_FINAL;
    for bad in [
        // nonce shortened, extended, changed
        good.replace("hNlF$k0,", "hNlF$k,"),
        good.replace("hNlF$k0,", "hNlF$k0x,"),
        good.replace("r=rOpr", "r=xOpr"),
        // only the client's half
        format!("c=biws,r={C_NONCE},p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="),
        // channel binding claims
        good.replace("c=biws", "c=eSws"),
        good.replace("c=biws", "c="),
        // proof flipped, short, not base64, missing
        good.replace("p=dHzb", "p=eHzb"),
        good.replace("AndVQ=", "AndV"),
        good.replace(",p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=", ",p=AAAA"),
        good.replace(",p=", ",p=!"),
        good.replace(",p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=", ""),
        // order and extensions
        good.replace("c=biws,", "") + ",c=biws",
        good.replace("c=biws,", "c=biws,m=x,"),
        String::new(),
    ] {
        let (session, _) = server(C_FIRST).unwrap();
        assert!(session.finish(&bad).is_err(), "{bad:?}");
    }
}

#[test]
fn malformed_client_first_is_refused() {
    for bad in [
        "y,,n=user,r=rOprNGfwEbeRWgbNEkqO",
        "p=tls-unique,,n=user,r=rOprNGfwEbeRWgbNEkqO",
        "n,a=admin,n=user,r=rOprNGfwEbeRWgbNEkqO",
        "n=user,r=rOprNGfwEbeRWgbNEkqO",
        "n,,r=rOprNGfwEbeRWgbNEkqO,n=user",
        "n,,m=ext,n=user,r=rOprNGfwEbeRWgbNEkqO",
        "n,,n=user,r=rOprNGfwEbeRWgbNEkqO,x=1",
        "n,,n=user",
        "n,,n=,r=rOprNGfwEbeRWgbNEkqO",
        "n,,n=us=2Cer,r=rOprNGfwEbeRWgbNEkqO",
        "n,,n=üser,r=rOprNGfwEbeRWgbNEkqO",
        "n,,n=user,r=short",
        "n,,n=user,r=rOprNGfw bRWgbNEkqOxx",
        "",
    ] {
        assert!(server(bad).is_err(), "{bad:?}");
    }
    let long = format!("n,,n={},r={C_NONCE}", "a".repeat(65));
    assert!(server(&long).is_err());
    let long = format!("n,,n=user,r={}", "a".repeat(257));
    assert!(server(&long).is_err());
}

#[test]
fn client_rejects_a_bad_server() {
    let mut client = ClientSession::new("user", "pencil", C_NONCE).unwrap();
    assert!(client.verify(S_FINAL).is_err(), "verify before respond");
    // server-first that doesn't extend our nonce, or doesn't extend it at all
    for bad in [
        S_FIRST.replace("r=rOpr", "r=xOpr"),
        format!("r={C_NONCE},s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"),
        S_FIRST.replace("i=4096", "i=4095"),
        S_FIRST.replace("i=4096", "i=99999999999"),
        S_FIRST.replace("i=4096", "i=-1"),
        S_FIRST.replace("s=W22", "s=!22"),
        S_FIRST.to_string() + ",x=1",
    ] {
        assert!(client.respond(&bad).is_err(), "{bad:?}");
    }
    client.respond(S_FIRST).unwrap();
    for bad in [
        "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G5=",
        "v=7rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=",
        "v=",
        "e=invalid-proof",
        "",
        "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=",
    ] {
        assert!(client.verify(bad).is_err(), "{bad:?}");
    }
    client.verify(S_FINAL).unwrap();
}

#[test]
fn names_and_passwords() {
    for ok in ["a", "user", "A-b_c.9", &"x".repeat(64)] {
        assert!(valid_name(ok), "{ok}");
    }
    for bad in ["", "a b", "a,b", "a=b", "ü", "-bob", "-", &"x".repeat(65)] {
        assert!(!valid_name(bad), "{bad}");
    }
    assert!(valid_password("12345678").is_ok());
    assert!(valid_password("1234567").is_err());
    assert!(valid_password(&"x".repeat(1025)).is_err());
    assert!(valid_password("pässword").is_err());
    assert!(valid_password("pass\tword").is_err());
}

use super::*;

#[test]
fn framing() -> Result<()> {
    let mut buf = Vec::new();
    for _ in 0..2 {
        write_frame(&mut buf, b"abc")?
    }
    assert_eq!(&buf[..7], b"\0\0\0\x03abc");
    for n in 0..7 {
        assert!(read_frame(&buf[..n]).is_err())
    }
    assert!(read_frame(&u32::MAX.to_be_bytes()[..]).is_err());
    struct Slow<'a>(&'a [u8]);
    impl Read for Slow<'_> {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(&mut b[..1])
        }
    }
    let mut stream = Slow(&buf);
    for _ in 0..2 {
        assert_eq!(read_frame(&mut stream)?, b"abc")
    }
    Ok(())
}
#[test]
fn signatures() -> Result<()> {
    let k = SigningKey::from_bytes(&[7; 32]);
    let p = Card {
        node: "A".into(),
        epoch: 1,
        sign: B64.encode(k.verifying_key()),
        seal: "".into(),
    };
    let sig = sign(&k, &MessageId::Text("42".into()))?;
    assert!(verify::<MessageId>(&p, &sig)? == MessageId::Text("42".into()));
    assert!(verify::<MessageId>(&p, &sig.replace("IjQyIg", "NDI")).is_err());
    assert!(decode::<MessageId>(b"42")? == MessageId::Number(42));
    assert!(decode::<MessageId>(b"42.0").is_err());
    assert!(decode::<Scope>(
        br#"{"project":"x","project":"x","scope":"x","seat":"x","role":"x","generation":1}"#
    )
    .is_err());
    assert!(
        decode::<Action>(br#"{"type":"dispatch","task":"a","digest":"b","command":"x"}"#).is_err()
    );
    assert_eq!(sig,"eyJhbGciOiJFZERTQSIsInR5cCI6IndmYy12MStqd3MifQ.IjQyIg.g7IQtlIWq9aYLHPCVcdlQ8rRlNHMxPj4vwW2Ylxza87DmIGTk_HWqbBfnA4Q1I3y6KKAzRCormBk3owBC2uSDg");
    Ok(())
}
fn pair() -> Result<(Connection, Connection)> {
    let a = Device::new("a".into(), 1);
    let b = Device::new("b".into(), 1);
    let create = |me: &Device, p: &Device| -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        schema(&db)?;
        db.execute("insert into device values(1,?)", [encode(me)?])?;
        db.execute(
            "insert into peers(alias,node,card) values('remote',?,?)",
            params![p.card.node, encode(&p.card)?],
        )?;
        Ok(db)
    };
    Ok((create(&a, &b)?, create(&b, &a)?))
}
fn scope() -> Scope {
    Scope {
        project: "p".into(),
        scope: "s".into(),
        seat: "w".into(),
        role: "r".into(),
        generation: 1,
    }
}
#[test]
fn holes_and_lost_receipt() -> Result<()> {
    let (a, mut b) = pair()?;
    let mut frames = vec![];
    for i in 1..=3 {
        queue(
            &a,
            "remote",
            i.to_string(),
            id(),
            scope(),
            None,
            Action::Probe,
        )?;
        frames.push(pending(&a, "remote")?.unwrap());
    }
    for i in [0, 2, 1, 0] {
        let s = &frames[i];
        {
            let tx = b.transaction()?;
            receive(&tx, "remote", s)?;
            tx.rollback()?;
        }
        let proof = receive(&b, "remote", s)?;
        assert_eq!(proof, receive(&b, "remote", s)?);
        confirm(&a, "remote", &proof)?;
    }
    assert_eq!(
        b.query_row("select count(*) from events", [], |r| r.get::<_, usize>(0))?,
        3
    );
    assert!(pending(&a, "remote")?.is_none());
    let mut e: Event = verify(&device(&a)?.card, &frames[0])?;
    e.binding = id();
    assert!(receive(&b, "remote", &sign(&device(&a)?.signer()?, &e)?).is_err());
    e.expires = now() - 1;
    assert!(e
        .check(&device(&a)?.card, &device(&b)?.card, now())
        .is_err());
    Ok(())
}
#[test]
fn sealed_and_authorized() -> Result<()> {
    let (a, b) = pair()?;
    let d = device(&b)?;
    let pk = crypto_box::PublicKey::from(key(&d.card.seal)?);
    let sk = SecretKey::from(key(&d.private)?);
    let task = "test".to_owned();
    let action = Action::Dispatch {
        digest: hash(&task),
        task,
    };
    queue(
        &a,
        "remote",
        "dispatch".into(),
        hash(encode(&("a", "b", "dispatch"))?),
        scope(),
        None,
        action,
    )?;
    let s = pending(&a, "remote")?.unwrap();
    let mut cipher = pk.seal(&mut OsRng, s.as_bytes()).unwrap();
    assert_eq!(sk.unseal(&cipher).unwrap(), s.as_bytes());
    assert!(SecretKey::generate(&mut OsRng).unseal(&cipher).is_err());
    cipher[35] ^= 1;
    assert!(sk.unseal(&cipher).is_err());
    assert!(receive(&b, "remote", &s).is_err());
    let g = Grant {
        scope: scope(),
        expires: now() + 60,
        reply: false,
        close: false,
        ack: false,
        status: false,
    };
    b.execute("update peers set grant_json=?", [encode(&g)?])?;
    receive(&b, "remote", &s)?;
    b.execute("update peers set revoked=1", [])?;
    assert!(receive(&b, "remote", &s).is_err());
    Ok(())
}

#[test]
fn failed_commit_does_not_produce_receipt() -> Result<()> {
    let (a, b) = pair()?;
    queue(&a, "remote", id(), id(), scope(), None, Action::Probe)?;
    let s = pending(&a, "remote")?.unwrap();
    b.execute_batch("CREATE TRIGGER full BEFORE UPDATE OF receipt ON events BEGIN SELECT RAISE(ABORT,'simulated storage failure'); END;")?;
    {
        let tx = b.unchecked_transaction()?;
        assert!(receive(&tx, "remote", &s).is_err());
    }
    assert_eq!(
        b.query_row("select count(*) from events", [], |r| r.get::<_, u64>(0))?,
        0
    );
    b.execute_batch("DROP TRIGGER full")?;
    let tx = b.unchecked_transaction()?;
    let proof = receive(&tx, "remote", &s)?;
    tx.commit()?;
    confirm(&a, "remote", &proof)?;
    Ok(())
}

#[test]
fn cross_peer_receipts_and_expired_grants() -> Result<()> {
    let (a, b) = pair()?;
    let (other, _) = pair()?;
    queue(&a, "remote", id(), id(), scope(), None, Action::Probe)?;
    let signed = pending(&a, "remote")?.unwrap();
    let receipt = receive(&b, "remote", &signed)?;
    assert!(confirm(&other, "remote", &receipt).is_err());
    assert!(receive(&other, "remote", &signed).is_err());
    let g = Grant {
        scope: scope(),
        expires: now() - 1,
        reply: true,
        ack: true,
        close: true,
        status: true,
    };
    b.execute("update peers set grant_json=?", [encode(&g)?])?;
    assert!(grant(&b, "remote").is_err());
    let mut e: Event = verify(&device(&a)?.card, &signed)?;
    e.recipient += 1;
    assert!(receive(&b, "remote", &sign(&device(&a)?.signer()?, &e)?).is_err());
    Ok(())
}

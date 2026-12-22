use nostr::nips::nip59::{GiftWrapBuilder, UnwrappedGift};
use nostr::prelude::{
    Event, EventBuilder, FinalizeEvent, FinalizeUnsignedEvent, Keys, Kind, Nip44, PublicKey, Tag,
    UnsignedEvent,
};
use serde::Serialize;
use std::error::Error;

#[derive(Serialize, Debug, PartialEq)]
pub struct Message {
    pub id: String,
    pub from: String,
    pub to: String,
    pub text: String,
    pub at: u64,
}

/// NIP-17: one gift wrap for the recipient and one for the sender's own inbox.
pub fn wrap(keys: &Keys, to: PublicKey, text: &str) -> Result<[Event; 2], String> {
    let rumor = EventBuilder::new(Kind::PrivateDirectMessage, text)
        .tag(Tag::public_key(to))
        .finalize_unsigned(keys.public_key());
    let gift = |receiver| {
        GiftWrapBuilder::new(receiver, rumor.clone())
            .finalize(keys)
            .map_err(|e| e.to_string())
    };
    Ok([gift(to)?, gift(keys.public_key())?])
}

/// `UnwrappedGift::from_gift_wrap` without its ban on seal tags: NIP-59 forbids them, but NIP-17
/// wants a disappearing message's `expiration` there, and Amethyst sends it.
fn open(keys: &Keys, wrap: &Event) -> Result<UnwrappedGift, Box<dyn Error>> {
    if wrap.kind != Kind::GiftWrap {
        return Err("Not a gift wrap".into());
    }
    wrap.verify()?;
    let seal = Event::from_json(keys.nip44_decrypt(&wrap.pubkey, &wrap.content)?)?;
    if seal.kind != Kind::Seal {
        return Err("Not a seal".into());
    }
    seal.verify()?;
    let rumor = UnsignedEvent::from_json(keys.nip44_decrypt(&seal.pubkey, &seal.content)?)?;
    rumor.verify_id()?;
    if rumor.pubkey != seal.pubkey {
        return Err("Sender mismatch".into());
    }
    Ok(UnwrappedGift {
        sender: seal.pubkey,
        rumor,
    })
}

pub fn unwrap(keys: &Keys, wrap: &Event) -> Result<Message, String> {
    let UnwrappedGift { sender, mut rumor } = open(keys, wrap).map_err(|e| e.to_string())?;
    let to: Vec<_> = rumor.tags.public_keys().collect();
    match (rumor.kind, to.as_slice()) {
        (Kind::PrivateDirectMessage, [to]) => Ok(Message {
            id: rumor.id().to_hex(),
            from: sender.to_hex(),
            to: to.to_hex(),
            text: rumor.content,
            at: rumor.created_at.as_secs(),
        }),
        _ => Err("Not a direct message".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_a_message_that_both_sides_can_read() {
        let (me, friend) = (Keys::generate(), Keys::generate());
        let [theirs, mine] = wrap(&me, friend.public_key(), "gg").unwrap();
        for event in [&theirs, &mine] {
            assert_eq!(event.kind, Kind::GiftWrap);
            assert_ne!(event.pubkey, me.public_key());
        }
        let received = unwrap(&friend, &theirs).unwrap();
        assert_eq!(received.from, me.public_key().to_hex());
        assert_eq!(received.to, friend.public_key().to_hex());
        assert_eq!(received.text, "gg");
        assert_eq!(unwrap(&me, &mine), Ok(received));
        assert!(unwrap(&Keys::generate(), &theirs).is_err());
        assert!(unwrap(&me, &theirs).is_err());
    }

    fn rumor(from: &Keys, to: &Keys) -> UnsignedEvent {
        let mut rumor = EventBuilder::new(Kind::PrivateDirectMessage, "gg")
            .tag(Tag::public_key(to.public_key()))
            .finalize_unsigned(from.public_key());
        rumor.ensure_id();
        rumor
    }

    fn encrypted(kind: Kind, from: &Keys, to: &Keys, json: String) -> EventBuilder {
        EventBuilder::new(kind, from.nip44_encrypt(&to.public_key(), &json).unwrap())
    }

    fn seal(from: &Keys, to: &Keys, rumor: &UnsignedEvent) -> Event {
        encrypted(Kind::Seal, from, to, rumor.as_json())
            .finalize(from)
            .unwrap()
    }

    fn gift(to: &Keys, seal: &Event) -> Event {
        let once = Keys::generate();
        encrypted(Kind::GiftWrap, &once, to, seal.as_json())
            .finalize(&once)
            .unwrap()
    }

    #[test]
    fn opens_a_disappearing_message() {
        let (me, friend) = (Keys::generate(), Keys::generate());
        let seal = encrypted(Kind::Seal, &friend, &me, rumor(&friend, &me).as_json())
            .tag(Tag::expiration(4_000_000_000.into()))
            .finalize(&friend)
            .unwrap();
        let message = unwrap(&me, &gift(&me, &seal)).unwrap();
        assert_eq!(message.from, friend.public_key().to_hex());
        assert_eq!(message.text, "gg");
    }

    #[test]
    fn refuses_a_forged_gift() {
        let (me, friend, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let refusal = |wrap: &Event| unwrap(&me, wrap).unwrap_err();
        let good = seal(&friend, &me, &rumor(&friend, &me));
        assert!(unwrap(&me, &gift(&me, &good)).is_ok());

        let mut wrong_kind = gift(&me, &good);
        wrong_kind.kind = Kind::Seal;
        assert_eq!(refusal(&wrong_kind), "Not a gift wrap");

        let mut unsigned = gift(&me, &good);
        unsigned.sig = good.sig;
        assert_eq!(refusal(&unsigned), "Invalid signature");

        let not_a_seal = encrypted(Kind::TextNote, &friend, &me, rumor(&friend, &me).as_json())
            .finalize(&friend)
            .unwrap();
        assert_eq!(refusal(&gift(&me, &not_a_seal)), "Not a seal");

        let mut bad_signature = good.clone();
        bad_signature.sig = not_a_seal.sig;
        assert_eq!(refusal(&gift(&me, &bad_signature)), "Invalid signature");

        let mut retagged = good.clone();
        retagged.tags.push(Tag::expiration(4_000_000_000.into()));
        assert_eq!(refusal(&gift(&me, &retagged)), "Invalid event ID");

        let mut wrong_id = rumor(&friend, &me);
        wrong_id.id = Some(good.id);
        let wrong_id = gift(&me, &seal(&friend, &me, &wrong_id));
        assert_eq!(refusal(&wrong_id), "invalid event ID");

        let forged_sender = gift(&me, &seal(&other, &me, &rumor(&friend, &me)));
        assert_eq!(refusal(&forged_sender), "Sender mismatch");
    }

    const SENDER: &str = "611df01bfcf85c26ae65453b772d8f1dfd25c264621c0277e1fc1518686faef9";

    fn recipient() -> Keys {
        Keys::parse("e108399bd8424357a710b606ae0c13166d853d327e47a6e5e038197346bdbf45").unwrap()
    }

    /// The example from NIP-59, which wraps a kind 1 rumor rather than a DM.
    #[test]
    fn opens_the_nip59_example() {
        let wrap: Event = serde_json::from_str(include_str!("nip59-example.json")).unwrap();
        let gift = open(&recipient(), &wrap).unwrap();
        assert_eq!(gift.sender.to_hex(), SENDER);
        assert_eq!(gift.rumor.content, "Are you going to the party tonight?");
        assert!(unwrap(&recipient(), &wrap).is_err());
    }

    /// A DM wrapped by nostr-tools' `nip17.wrapEvent`, between the NIP-59 example keys.
    #[test]
    fn reads_a_dm_from_nostr_tools() {
        let wrap: Event = serde_json::from_str(include_str!("nostr-tools-dm.json")).unwrap();
        let message = unwrap(&recipient(), &wrap).unwrap();
        assert_eq!(message.from, SENDER);
        assert_eq!(message.to, recipient().public_key().to_hex());
        assert_eq!(message.text, "Hola, que tal?");
    }
}

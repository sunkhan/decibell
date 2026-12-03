//! Media across an MLS epoch change, through the group driver itself
//! (audit 2, C-40): real `Driver`s with real OpenMLS groups, the community
//! server played by the test (it answers the committer, then broadcasts the
//! commit, as `src/community/main.cpp` does), every member's media sealed and
//! opened with the key ring the driver keeps, one voice packet per 20 ms.
//!
//! What is counted: packets a member sends that another member can't open
//! (wrong epoch: dropped before the jitter buffer, a gap in that voice).
//! "Merges N packets later": the commit reaches that member after the
//! committer has sent N packets since its own merge.

use super::*;
use crate::media::frame_crypto::{new_shared, open_audio, AudioSealer, Kind};
use crate::net::proto::Packet;
use prost::Message as _;

const CHANNEL: &str = "voice-lounge";
const FRAME: Duration = Duration::from_millis(20);

struct Member {
    d: Driver,
    out: mpsc::Receiver<Vec<u8>>,
}

impl Member {
    fn new(uid: i64) -> Member {
        let identity = IdentityKeys::generate(1).unwrap();
        let provider = OpenMlsRustCrypto::default();
        let sign_pub = identity.sign_public().unwrap().to_vec();
        let signer = SignatureKeyPair::from_raw(SignatureScheme::ED25519, identity.sign_priv.clone(), sign_pub.clone());
        signer.store(provider.storage()).unwrap();
        let credential: Credential = BasicCredential::new(credential_identity(uid)).into();
        let credential = CredentialWithKey { credential, signature_key: signer.to_public_vec().into() };
        let (write_tx, out) = mpsc::channel(64);
        // As `start` builds it, without spawning `run`: the test calls the
        // handlers `run` would.
        let d = Driver {
            state: Arc::new(Mutex::new(AppState::default())),
            server_id: "local".into(),
            channel_id: CHANNEL.into(),
            uid,
            write_tx,
            ring: new_shared(&uid.to_string()),
            provider,
            signer,
            credential,
            own_sign_pub: sign_pub,
            group: None,
            phase: Phase::FetchingInfo,
            pending: Pending::None,
            pending_self_update: false,
            pending_epoch: 0,
            sent_at: Instant::now(),
            last_self_update: Instant::now(),
            self_update_every: self_update_interval(uid),
            join_attempts: 0,
            roster: HashSet::new(),
            verified: HashMap::new(),
            unverified: Vec::new(),
            ghost_since: HashMap::new(),
            last_state: String::new(),
            prefetches: HashMap::new(),
        };
        Member { d, out }
    }

    fn name(&self) -> String {
        self.d.uid.to_string()
    }

    fn ring(&self) -> Arc<KeyRing> {
        self.d.ring.load_full()
    }

    fn epoch(&self) -> u64 {
        self.d.group.as_ref().map(|g| g.epoch().as_u64()).unwrap_or(0)
    }

    /// The next packet the driver sent to the server.
    fn sent(&mut self) -> packet::Payload {
        let bytes = self.out.try_recv().expect("the driver sent a packet");
        Packet::decode(&bytes[..]).unwrap().payload.unwrap()
    }
}

/// Every member's identity verified by every other (central's key directory,
/// which `after_merge` consults, already answered).
fn trust_all(members: &mut [&mut Member]) {
    let keys: Vec<(i64, Vec<u8>)> = members.iter().map(|m| (m.d.uid, m.d.own_sign_pub.clone())).collect();
    for m in members.iter_mut() {
        for (uid, key) in &keys {
            if *uid != m.d.uid {
                m.d.verified.insert(*uid, key.clone());
            }
        }
    }
}

/// The server's view: the group's epoch and latest GroupInfo.
struct Ds {
    epoch: u64,
    info: Vec<u8>,
}

/// A commit the server accepted: what it broadcasts to everyone else.
struct Accepted {
    epoch: u64,
    sender: String,
    commit: Vec<u8>,
}

async fn create(a: &mut Member) -> Ds {
    a.d.on_group_info(false, 0, Vec::new()).await;
    let packet::Payload::MlsGroupCreateReq(req) = a.sent() else { panic!("expected the create") };
    a.d.on_commit_res(true, String::new(), 0).await;
    Ds { epoch: 0, info: req.group_info }
}

/// The server takes `m`'s commit request (sent already), moves its epoch on
/// and answers `m` — before the broadcast, as the community server does.
async fn accept_commit(m: &mut Member, ds: &mut Ds) -> Accepted {
    let packet::Payload::MlsCommitReq(req) = m.sent() else { panic!("expected a commit") };
    assert_eq!(req.epoch, ds.epoch + 1);
    ds.epoch = req.epoch;
    if !req.group_info.is_empty() {
        ds.info = req.group_info;
    }
    m.d.on_commit_res(true, String::new(), req.epoch).await;
    Accepted { epoch: req.epoch, sender: m.name(), commit: req.commit }
}

async fn broadcast(to: &mut Member, c: &Accepted) {
    to.d.on_commit_broadcast(c.epoch, c.sender.clone(), c.commit.clone()).await;
}

async fn join(j: &mut Member, ds: &mut Ds) -> Accepted {
    j.d.on_group_info(true, ds.epoch, ds.info.clone()).await;
    accept_commit(j, ds).await
}

/// alice (10) creates the group; the others join in turn, every member
/// merging every join at once. All at one epoch, all hearing each other.
async fn group_of(uids: &[i64]) -> (Vec<Member>, Ds) {
    let mut members: Vec<Member> = uids.iter().map(|&u| Member::new(u)).collect();
    {
        let mut refs: Vec<&mut Member> = members.iter_mut().collect();
        trust_all(&mut refs);
    }
    let mut ds = create(&mut members[0]).await;
    for i in 1..members.len() {
        let c = join(&mut members[i], &mut ds).await;
        for m in members[..i].iter_mut() {
            broadcast(m, &c).await;
        }
    }
    for m in &members {
        assert_eq!(m.epoch(), ds.epoch);
        assert!(m.ring().can_send());
    }
    (members, ds)
}

/// One voice payload: the packet-exact check compares what opens with this.
fn payload(from: &str, seq: u16) -> Vec<u8> {
    let mut p = vec![0u8];
    p.extend_from_slice(from.as_bytes());
    p.extend_from_slice(&seq.to_le_bytes());
    p.extend_from_slice(&[0x5a; 60]);
    p
}

/// `from` sends packet `seq` at `t`: sealed with its ring as the driver left
/// it (`sealing` overrides it), opened by each of `to`. True = opened, and
/// to exactly what was sent.
fn speak(from: &Member, sealing: Option<&KeyRing>, seq: u16, t: Instant, to: &[&Member]) -> Vec<bool> {
    let ring = from.ring();
    let ring = sealing.unwrap_or(&ring);
    let plain = payload(&from.name(), seq);
    let sealed = AudioSealer::new(Kind::Voice).seal_at(ring, seq, &plain, t).expect("can send");
    to.iter()
        .map(|r| match open_audio(&r.ring(), Kind::Voice, &from.name(), seq, &sealed) {
            Some(opened) => {
                assert_eq!(opened, plain, "opened to something else");
                true
            }
            None => false,
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Policy {
    /// The committer seals with the new epoch as soon as it has merged
    /// (`KeyRing::rotated`: the code before this fix).
    AtOnce,
    /// As the driver now does after its own self-update.
    Driver,
}

/// alice self-updates; each other member merges the broadcast `merge_at[i]`
/// packets after alice merged. The number of alice's packets each other
/// member could not open, out of 40 (800 ms).
async fn committer_drops(uids: &[i64], merge_at: &[usize], policy: Policy) -> Vec<usize> {
    let (mut members, mut ds) = group_of(uids).await;
    let e0 = ds.epoch;
    members[0].d.commit_self_update().await;
    let before = members[0].ring();
    let t0 = Instant::now();
    let (first, rest) = members.split_at_mut(1);
    let alice = &mut first[0];
    let c = accept_commit(alice, &mut ds).await;
    assert_eq!(alice.epoch(), e0 + 1);
    let at_once = alice.ring().without_seal_grace();
    match policy {
        Policy::Driver => {
            let until = alice.ring().seal_previous_until().expect("a self-update keeps sealing the previous epoch");
            assert!(until >= t0 + OWN_COMMIT_SEAL_GRACE && until <= Instant::now() + OWN_COMMIT_SEAL_GRACE);
            assert_eq!(alice.ring().sealing_epoch_at(t0), Some(e0 as u32), "the old epoch at first");
            assert_eq!(alice.ring().sealing_epoch_at(until), Some((e0 + 1) as u32), "the new one at the deadline");
        }
        Policy::AtOnce => assert_eq!(at_once.sealing_epoch_at(t0), Some((e0 + 1) as u32)),
    }
    assert_eq!(before.sealing_epoch_at(t0), Some(e0 as u32));
    let mut drops = vec![0usize; rest.len()];
    for k in 0..40usize {
        for (i, m) in rest.iter_mut().enumerate() {
            if merge_at[i] == k {
                broadcast(m, &c).await;
                assert_eq!(m.epoch(), e0 + 1);
            }
        }
        let receivers: Vec<&Member> = rest.iter().collect();
        let t = t0 + FRAME * k as u32;
        let sealing = (policy == Policy::AtOnce).then_some(&at_once);
        for (i, ok) in speak(alice, sealing, 1_000 + k as u16, t, &receivers).into_iter().enumerate() {
            if !ok {
                drops[i] += 1;
            }
        }
    }
    drops
}

/// The committer's packets across its own periodic self-update, two members
/// then three, the others merging 0 to 10 packets (0–200 ms) after the
/// committer. Before the fix (sealing with the new epoch at once) each
/// member lost exactly the packets sent before it merged; with the driver's
/// grace none is lost.
#[tokio::test]
async fn a_self_update_loses_none_of_the_committers_packets() {
    let mut table = String::new();
    for n in 0..=10usize {
        let two_at_once = committer_drops(&[10, 20], &[n], Policy::AtOnce).await;
        let two = committer_drops(&[10, 20], &[n], Policy::Driver).await;
        let three_at_once = committer_drops(&[10, 20, 30], &[n, 10 - n], Policy::AtOnce).await;
        let three = committer_drops(&[10, 20, 30], &[n, 10 - n], Policy::Driver).await;
        table.push_str(&format!(
            "  N={n:>2}: two members: at once {two_at_once:?}, driver {two:?}; three (bob at N, carol at 10-N): at once {three_at_once:?}, driver {three:?}\n"
        ));
        assert_eq!(two_at_once, vec![n], "before the fix: every packet before the merge is lost");
        assert_eq!(three_at_once, vec![n, 10 - n]);
        assert_eq!(two, vec![0], "N={n}");
        assert_eq!(three, vec![0, 0], "N={n}");
    }
    println!("committer's packets the others could not open, of 40:\n{table}");
}

/// A commit that removes someone switches at once: the removed member opens
/// nothing the remover sends after its merge, and no grace is set.
#[tokio::test]
async fn a_removal_switches_sealing_at_once() {
    let (mut members, mut ds) = group_of(&[10, 20, 30]).await;
    let e0 = ds.epoch;
    let carol_leaf = leaves(members[0].d.group.as_ref().unwrap())
        .into_iter()
        .find(|l| l.uid == 30)
        .unwrap()
        .index;
    members[0].d.commit_remove(vec![carol_leaf]).await;
    let t0 = Instant::now();
    let c = accept_commit(&mut members[0], &mut ds).await;
    let alice_ring = members[0].ring();
    assert_eq!(alice_ring.seal_previous_until(), None, "no grace after a removal");
    assert_eq!(alice_ring.sealing_epoch_at(t0), Some((e0 + 1) as u32), "the new epoch at once");
    // Bob merges at once; carol learns of her removal 3 packets later.
    broadcast(&mut members[1], &c).await;
    for k in 0..20usize {
        if k == 3 {
            broadcast(&mut members[2], &c).await;
        }
        let (a, rest) = members.split_at(1);
        let heard = speak(&a[0], None, 2_000 + k as u16, t0 + FRAME * k as u32, &[&rest[0], &rest[1]]);
        assert_eq!(heard, vec![true, false], "packet {k}: bob hears alice, carol never");
    }
}

/// A member who joins while someone is in a self-update's grace hears that
/// member as soon as both are in the join's epoch: the join ends the grace
/// (any later rotation does), so nobody seals with an epoch two behind.
#[tokio::test]
async fn a_join_during_a_grace_is_heard_and_heard_from_by_its_end() {
    let (mut members, mut ds) = group_of(&[10, 20]).await;
    let e0 = ds.epoch;
    members[0].d.commit_self_update().await;
    let t0 = Instant::now();
    let update = accept_commit(&mut members[0], &mut ds).await;
    let until = members[0].ring().seal_previous_until().unwrap();
    // Bob merges the update 2 packets later; dave joins at packet 5 (on the
    // GroupInfo of the update's epoch) and both merge his commit at 7.
    let mut dave = Member::new(40);
    {
        let (a, b) = members.split_at_mut(1);
        trust_all(&mut [&mut a[0], &mut b[0], &mut dave]);
    }
    let mut join_commit = None;
    let mut alice_heard_by_dave = Vec::new();
    for k in 0..30usize {
        let t = t0 + FRAME * k as u32;
        if k == 2 {
            broadcast(&mut members[1], &update).await;
        }
        if k == 5 {
            join_commit = Some(join(&mut dave, &mut ds).await);
            assert_eq!(dave.epoch(), e0 + 2);
        }
        if k == 7 {
            let c = join_commit.as_ref().unwrap();
            broadcast(&mut members[0], c).await;
            broadcast(&mut members[1], c).await;
            let ring = members[0].ring();
            assert_eq!(ring.seal_previous_until(), None, "the join ended alice's grace");
            assert!(t < until, "still inside the grace's time");
            assert_eq!(ring.sealing_epoch_at(t), Some((e0 + 2) as u32));
        }
        let heard = speak(&members[0], None, 3_000 + k as u16, t, &[&members[1], &dave]);
        assert!(heard[0], "packet {k}: bob always hears alice");
        alice_heard_by_dave.push(heard[1]);
        // From dave's join on, bob hears dave and dave hears bob once both
        // are in dave's epoch (bob merged at 7).
        if k >= 7 {
            let from_bob = speak(&members[1], None, 4_000 + k as u16, t, &[&dave]);
            assert!(from_bob[0], "packet {k}: dave hears bob");
        }
    }
    let first = alice_heard_by_dave.iter().position(|&h| h).unwrap();
    assert_eq!(first, 7, "dave hears alice from her merge of his join");
    assert!(alice_heard_by_dave[first..].iter().all(|&h| h));
    assert!(t0 + FRAME * first as u32 <= until, "no later than the grace's end");
}

/// Members other than the committer: each seals with the new epoch as soon
/// as it merges, so a member that merges the broadcast later than another
/// loses the other's packets in between. Holds today for a self-update by
/// someone else and for any join (`Sealing::AtOnce`); the grace covers only
/// the committer's own packets (the direction decided for C-40).
#[tokio::test]
#[ignore = "C-40 follow-up (finding): at a self-update or a join a member that merges the broadcast after another loses the other's packets until it merges; the grace covers only the committer's own packets"]
async fn no_member_loses_anyones_packets_when_merges_differ() {
    // A self-update by alice: bob merges at 2, carol at 6.
    let (mut members, mut ds) = group_of(&[10, 20, 30]).await;
    members[0].d.commit_self_update().await;
    let t0 = Instant::now();
    let update = accept_commit(&mut members[0], &mut ds).await;
    let mut bob_lost_by_carol = 0;
    for k in 0..20usize {
        if k == 2 {
            broadcast(&mut members[1], &update).await;
        }
        if k == 6 {
            broadcast(&mut members[2], &update).await;
        }
        let heard = speak(&members[1], None, 5_000 + k as u16, t0 + FRAME * k as u32, &[&members[0], &members[2]]);
        bob_lost_by_carol += (!heard[1]) as usize;
    }
    // A join: dave's packets until each merges, and alice's (merged at 1)
    // until bob merges at 5.
    let mut dave = Member::new(40);
    {
        let (a, b) = members.split_at_mut(1);
        let (b, c) = b.split_at_mut(1);
        trust_all(&mut [&mut a[0], &mut b[0], &mut c[0], &mut dave]);
    }
    let c = join(&mut dave, &mut ds).await;
    let t1 = Instant::now();
    let (mut dave_lost, mut alice_lost_by_bob) = (0, 0);
    for k in 0..20usize {
        if k == 1 {
            broadcast(&mut members[0], &c).await;
            broadcast(&mut members[2], &c).await;
        }
        if k == 5 {
            broadcast(&mut members[1], &c).await;
        }
        let t = t1 + FRAME * k as u32;
        let from_dave = speak(&dave, None, 6_000 + k as u16, t, &[&members[0], &members[1], &members[2]]);
        dave_lost += from_dave.iter().filter(|h| !**h).count();
        let from_alice = speak(&members[0], None, 7_000 + k as u16, t, &[&members[1]]);
        alice_lost_by_bob += (!from_alice[0]) as usize;
    }
    println!("lost: bob's by carol {bob_lost_by_carol}, dave's {dave_lost}, alice's by bob {alice_lost_by_bob}");
    assert_eq!((bob_lost_by_carol, dave_lost, alice_lost_by_bob), (0, 0, 0));
}

/// The cost the grace has to cover, in process: a member's merge of a
/// broadcast commit (process + merge + export) against the committer's merge
/// of its own. Printed for the report; asserted only loosely.
#[tokio::test]
async fn merge_times_in_process() {
    let (mut members, mut ds) = group_of(&[10, 20, 30]).await;
    let mut own = Duration::ZERO;
    let mut theirs = Duration::ZERO;
    const ROUNDS: u32 = 20;
    for r in 0..ROUNDS {
        let who = (r % 3) as usize;
        members[who].d.commit_self_update().await;
        let t = Instant::now();
        let c = accept_commit(&mut members[who], &mut ds).await;
        own += t.elapsed();
        for (i, m) in members.iter_mut().enumerate() {
            if i != who {
                let t = Instant::now();
                broadcast(m, &c).await;
                theirs += t.elapsed();
            }
        }
    }
    let own = own / ROUNDS;
    let theirs = theirs / (2 * ROUNDS);
    println!("merge of our own commit: {own:?}; of a broadcast one: {theirs:?} (debug build)");
    assert!(theirs < OWN_COMMIT_SEAL_GRACE / 4, "merging takes a fraction of the grace");
}

//! Media across an MLS epoch change, through the group driver itself
//! (audit 2, C-40): real `Driver`s with real OpenMLS groups, the community
//! server played by the test (it answers the committer, then broadcasts the
//! commit, as `src/community/main.cpp` does), every member's media sealed and
//! opened with the key ring the driver keeps, one voice packet per 20 ms.
//!
//! What is counted: packets (voice, and video frames) a member sends that
//! another member can't open (wrong epoch: dropped before the jitter buffer,
//! a gap in that voice or a lost frame). "Merges N packets later": the commit
//! reaches that member N packets (20 ms each) after the committer merged it.
//! Every merge happens at its packet's simulated time (`Driver::clock`), so
//! the sealing grace runs on the same clock as the packets.

use super::*;
use crate::media::frame_crypto::{new_shared, next_stream_salt, open_audio, open_video_frame, seal_video_frame_at, AudioSealer, Kind};
use crate::net::proto::Packet;
use prost::Message as _;

const CHANNEL: &str = "voice-lounge";
const FRAME: Duration = Duration::from_millis(20);

struct Member {
    d: Driver,
    out: mpsc::Receiver<Vec<u8>>,
    /// Its screen share's stream salt (video frames).
    salt: u32,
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
            clock: None,
        };
        Member { d, out, salt: next_stream_salt() }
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
    // The joins that build the group happened long enough ago that their
    // sealing graces are over.
    let long_ago = Instant::now().checked_sub(SEALING_GRACE * 2).expect("the clock is past the grace");
    for m in members.iter_mut() {
        m.d.clock = Some(long_ago);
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

/// The steps' clock.
fn at(t0: Instant, k: usize) -> Instant {
    t0 + FRAME * k as u32
}

/// Every member in `from` sends a voice packet and a video frame at step
/// `k`, sealed with its ring as the driver left it; every member in `to`
/// (but the sender) opens both. Adds what didn't open to `lost`, per
/// (sender, receiver).
fn traffic(from: &[&Member], to: &[&Member], k: usize, t: Instant, lost: &mut HashMap<(String, String), usize>) {
    for f in from {
        let name = f.name();
        let seq = k as u16;
        let ring = f.ring();
        let plain = payload(&name, seq);
        let voice = AudioSealer::new(Kind::Voice).seal_at(&ring, seq, &plain, t);
        let frame = vec![(k % 251) as u8; 900];
        let video = seal_video_frame_at(&ring, f.salt, k as u32, k.is_multiple_of(30), 3, &frame, t);
        for r in to.iter().filter(|r| r.name() != name) {
            let rr = r.ring();
            let v = voice.as_ref().and_then(|s| open_audio(&rr, Kind::Voice, &name, seq, s));
            let w = video.as_ref().and_then(|s| open_video_frame(&rr, &name, k as u32, k.is_multiple_of(30), 3, s));
            if let Some(v) = &v {
                assert_eq!(v, &plain);
            }
            if let Some(w) = &w {
                assert_eq!(w, &frame);
            }
            let missed = (v.is_none() as usize) + (w.is_none() as usize);
            *lost.entry((name.clone(), r.name())).or_default() += missed;
        }
    }
}

fn total(lost: &HashMap<(String, String), usize>) -> usize {
    lost.values().sum()
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Policy {
    /// Every member seals with the new epoch as soon as it has merged
    /// (`KeyRing::rotated`: the code before this fix).
    AtOnce,
    /// As the driver now does.
    Driver,
}

/// alice self-updates at step 0; bob merges the broadcast at `merge_at[0]`,
/// carol (if there) at `merge_at[1]`. Every member talks and shares its
/// screen all along (40 steps, 800 ms); what each lost of each.
async fn self_update_losses(uids: &[i64], merge_at: &[usize], policy: Policy) -> HashMap<(String, String), usize> {
    let (mut members, mut ds) = group_of(uids).await;
    let e0 = ds.epoch;
    let t0 = Instant::now();
    members[0].d.commit_self_update().await;
    members[0].d.clock = Some(t0);
    let c = accept_commit(&mut members[0], &mut ds).await;
    assert_eq!(members[0].epoch(), e0 + 1);
    let mut lost = HashMap::new();
    for k in 0..40usize {
        let t = at(t0, k);
        for (i, m) in members[1..].iter_mut().enumerate() {
            if merge_at[i] == k {
                m.d.clock = Some(t);
                broadcast(m, &c).await;
                assert_eq!(m.epoch(), e0 + 1);
            }
        }
        if policy == Policy::AtOnce {
            // Before the fix: whoever has merged seals with the new epoch.
            for m in members.iter() {
                let r = m.ring().without_seal_grace();
                m.d.ring.store(Arc::new(r));
            }
        }
        let all: Vec<&Member> = members.iter().collect();
        traffic(&all, &all, k, t, &mut lost);
    }
    lost
}

fn lost_of(lost: &HashMap<(String, String), usize>, from: i64, to: i64) -> usize {
    lost.get(&(from.to_string(), to.to_string())).copied().unwrap_or(0)
}

/// A self-update with two members, then three, the others merging 0 to 10
/// packets (0–200 ms) after the committer and after each other, voice and
/// video. Before the fix (sealing with the new epoch at merge) a member lost
/// every packet of the committer sent before it merged, and the packets of
/// any member that merged before it; with the grace nobody loses anything.
#[tokio::test]
async fn a_self_update_loses_no_packet_of_anyones() {
    let mut table = String::new();
    for n in 0..=10usize {
        let two_at_once = self_update_losses(&[10, 20], &[n], Policy::AtOnce).await;
        let two = self_update_losses(&[10, 20], &[n], Policy::Driver).await;
        let three_at_once = self_update_losses(&[10, 20, 30], &[n, 10 - n], Policy::AtOnce).await;
        let three = self_update_losses(&[10, 20, 30], &[n, 10 - n], Policy::Driver).await;
        table.push_str(&format!(
            "  N={n:>2}: two members, alice's lost by bob: at once {}, driver {}; three (bob at N, carol at 10-N): at once alice's by bob {} / by carol {}, bob's by carol {}, carol's by bob {}; driver: {} in all\n",
            lost_of(&two_at_once, 10, 20), lost_of(&two, 10, 20),
            lost_of(&three_at_once, 10, 20), lost_of(&three_at_once, 10, 30),
            lost_of(&three_at_once, 20, 30), lost_of(&three_at_once, 30, 20),
            total(&three)
        ));
        // Before the fix: two items (voice, video) per packet sent before the merge.
        assert_eq!(lost_of(&two_at_once, 10, 20), 2 * n);
        assert_eq!(lost_of(&three_at_once, 10, 30), 2 * (10 - n));
        let (early, late) = if n <= 10 - n { (20, 30) } else { (30, 20) };
        assert_eq!(lost_of(&three_at_once, early, late), 2 * n.abs_diff(10 - n), "N={n}");
        assert_eq!(total(&two), 0, "N={n}: {two:?}");
        assert_eq!(total(&three), 0, "N={n}: {three:?}");
    }
    println!("packets and frames lost (each step: one voice packet and one video frame per member), of 40 steps:\n{table}");
}

/// After the grace each member seals with the new epoch.
#[tokio::test]
async fn the_grace_ends_on_the_new_epoch() {
    let (mut members, mut ds) = group_of(&[10, 20, 30]).await;
    let e0 = ds.epoch as u32;
    let t0 = Instant::now();
    members[0].d.commit_self_update().await;
    members[0].d.clock = Some(t0);
    let c = accept_commit(&mut members[0], &mut ds).await;
    for (k, m) in members[1..].iter_mut().enumerate() {
        m.d.clock = Some(at(t0, 3 * (k + 1)));
        broadcast(m, &c).await;
    }
    for (k, m) in members.iter().enumerate() {
        let merged = at(t0, 3 * k);
        let ring = m.ring();
        assert_eq!(ring.seal_previous_until(), Some(merged + SEALING_GRACE), "member {k}");
        assert_eq!(ring.sealing_epoch_at(merged), Some(e0));
        assert_eq!(ring.sealing_epoch_at(merged + SEALING_GRACE - Duration::from_millis(1)), Some(e0));
        assert_eq!(ring.sealing_epoch_at(merged + SEALING_GRACE), Some(e0 + 1));
    }
}

/// A commit that removes someone switches at once, also inside a grace: the
/// removed member opens nothing the others send once they merged.
#[tokio::test]
async fn a_removal_switches_sealing_at_once_even_inside_a_grace() {
    for inside_a_grace in [false, true] {
        let (mut members, mut ds) = group_of(&[10, 20, 30]).await;
        let t0 = Instant::now();
        if inside_a_grace {
            // bob's self-update, merged by everyone at step 0: everyone in a grace.
            members[1].d.commit_self_update().await;
            members[1].d.clock = Some(t0);
            let c = accept_commit(&mut members[1], &mut ds).await;
            for i in [0, 2] {
                members[i].d.clock = Some(t0);
                broadcast(&mut members[i], &c).await;
            }
            assert!(members[0].ring().seal_previous_until().is_some());
        }
        let e1 = ds.epoch as u32;
        let carol_leaf = leaves(members[0].d.group.as_ref().unwrap()).into_iter().find(|l| l.uid == 30).unwrap().index;
        members[0].d.commit_remove(vec![carol_leaf]).await;
        members[0].d.clock = Some(at(t0, 2));
        let c = accept_commit(&mut members[0], &mut ds).await;
        let alice_ring = members[0].ring();
        assert_eq!(alice_ring.seal_previous_until(), None, "no grace after a removal");
        assert_eq!(alice_ring.sealing_epoch_at(at(t0, 2)), Some(e1 + 1), "the new epoch at once");
        // Bob merges 1 packet later, carol learns of her removal 3 packets later.
        let mut lost = HashMap::new();
        for k in 2..20usize {
            let t = at(t0, k);
            if k == 3 {
                members[1].d.clock = Some(t);
                broadcast(&mut members[1], &c).await;
                assert_eq!(members[1].ring().seal_previous_until(), None);
            }
            if k == 5 {
                broadcast(&mut members[2], &c).await;
            }
            let (a, rest) = members.split_at(1);
            let senders: Vec<&Member> = if k >= 3 { vec![&a[0], &rest[0]] } else { vec![&a[0]] };
            traffic(&senders, &[&rest[1]], k, t, &mut lost);
        }
        assert_eq!(lost_of(&lost, 10, 30), 2 * 18, "carol opens nothing of alice's after alice's merge");
        assert_eq!(lost_of(&lost, 20, 30), 2 * 17, "nor of bob's after bob's");
    }
}

/// Two commits inside one grace: alice self-updates at step 0 (bob merges at
/// 3, carol at 6), bob self-updates at 8 (alice merges at 10, carol at 14).
/// After merging the second, a member seals with the epoch before the newest,
/// never two behind; carol, still in her first grace between 8 and 14, seals
/// with the oldest, which members already on the newest epoch still open (an
/// epoch stays openable for 2 s after it stopped being current, two of them
/// when commits come this close). Nobody loses anything, voice or video.
#[tokio::test]
async fn two_commits_inside_one_grace_lose_nothing() {
    let (mut members, mut ds) = group_of(&[10, 20, 30]).await;
    let e0 = ds.epoch as u32;
    let t0 = Instant::now();
    members[0].d.commit_self_update().await;
    members[0].d.clock = Some(t0);
    let c1 = accept_commit(&mut members[0], &mut ds).await;
    let mut c2 = None;
    let mut lost = HashMap::new();
    for k in 0..60usize {
        let t = at(t0, k);
        match k {
            3 => {
                members[1].d.clock = Some(t);
                broadcast(&mut members[1], &c1).await;
            }
            6 => {
                members[2].d.clock = Some(t);
                broadcast(&mut members[2], &c1).await;
            }
            8 => {
                members[1].d.commit_self_update().await;
                members[1].d.clock = Some(t);
                c2 = Some(accept_commit(&mut members[1], &mut ds).await);
                let ring = members[1].ring();
                assert_eq!(ring.sealing_epoch_at(t), Some(e0 + 1), "bob: the epoch before the newest, not {e0}");
            }
            10 => {
                members[0].d.clock = Some(t);
                broadcast(&mut members[0], c2.as_ref().unwrap()).await;
                assert_eq!(members[0].ring().sealing_epoch_at(t), Some(e0 + 1), "alice: the epoch before the newest");
            }
            14 => {
                assert_eq!(members[2].ring().sealing_epoch_at(t), Some(e0), "carol: still in her first grace");
                members[2].d.clock = Some(t);
                broadcast(&mut members[2], c2.as_ref().unwrap()).await;
                assert_eq!(members[2].ring().sealing_epoch_at(t), Some(e0 + 1));
            }
            _ => {}
        }
        let all: Vec<&Member> = members.iter().collect();
        traffic(&all, &all, k, t, &mut lost);
    }
    assert_eq!(total(&lost), 0, "{lost:?}");
    for m in &members {
        assert_eq!(m.ring().sealing_epoch_at(at(t0, 59)), Some(e0 + 2), "{}: on the newest epoch after the graces", m.name());
    }
}

/// A join: dave's external commit adds him and removes nobody, so the
/// members keep sealing with the epoch they had for the grace (dave holds
/// only the new one: he hears each member from its merge + the grace), and
/// merging up to 10 packets apart they lose none of each other's packets.
/// Dave's own first packets are lost by each member until it merges his
/// commit (he holds no earlier epoch to seal with): as before the fix.
#[tokio::test]
async fn a_join_loses_none_of_the_members_packets() {
    let grace_steps = (SEALING_GRACE.as_millis() / FRAME.as_millis()) as usize;
    for spread in [0usize, 4, 10] {
        let (mut members, mut ds) = group_of(&[10, 20, 30]).await;
        let mut dave = Member::new(40);
        {
            let (a, b) = members.split_at_mut(1);
            let (b, c) = b.split_at_mut(1);
            trust_all(&mut [&mut a[0], &mut b[0], &mut c[0], &mut dave]);
        }
        let t0 = Instant::now();
        dave.d.clock = Some(t0);
        let c = join(&mut dave, &mut ds).await;
        // alice merges at once, bob at spread / 2, carol at spread.
        let merge_at = [0, spread / 2, spread];
        let mut lost = HashMap::new();
        for k in 0..60usize {
            let t = at(t0, k);
            for (i, m) in members.iter_mut().enumerate() {
                if merge_at[i] == k {
                    m.d.clock = Some(t);
                    broadcast(m, &c).await;
                    assert!(m.ring().seal_previous_until().is_some(), "a join removes nobody: the grace");
                }
            }
            let olds: Vec<&Member> = members.iter().collect();
            traffic(&olds, &olds, k, t, &mut lost);
            traffic(&[&dave], &olds, k, t, &mut lost);
            traffic(&olds, &[&dave], k, t, &mut lost);
        }
        let among_members: usize = [10, 20, 30]
            .iter()
            .flat_map(|&a| [10, 20, 30].map(move |b| (a, b)))
            .filter(|(a, b)| a != b)
            .map(|(a, b)| lost_of(&lost, a, b))
            .sum();
        let dave_lost: Vec<usize> = [10, 20, 30].iter().map(|&m| lost_of(&lost, 40, m)).collect();
        let dave_missed: Vec<usize> = [10, 20, 30].iter().map(|&m| lost_of(&lost, m, 40)).collect();
        println!("join, members merging {merge_at:?}: among members {among_members} lost; dave's lost by each {dave_lost:?}; each one's lost by dave {dave_missed:?}");
        assert_eq!(among_members, 0, "spread {spread}");
        // Dave's packets before each member's merge (voice + video each).
        assert_eq!(dave_lost, merge_at.map(|m| 2 * m).to_vec());
        // Dave hears each member from its merge + the grace.
        assert_eq!(dave_missed, merge_at.map(|m| 2 * (m + grace_steps)).to_vec());
    }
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
    println!("merge of our own commit: {own:?}; of a broadcast one: {theirs:?}");
    assert!(theirs < SEALING_GRACE / 4, "merging takes a fraction of the grace");
}

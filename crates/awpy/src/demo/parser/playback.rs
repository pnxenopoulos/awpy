use std::collections::HashSet;

use pbdems2::{DemoParser, PlaybackSession, PreparedPlayback, PropertyFilter};

use crate::entity::{ClassInfo, SerializerContainer};
use crate::error::Result;

use super::{Context, Cs2Adapter, DEFAULT_TICK_INTERVAL, GameEvent, HEADER_SIZE, Parser};
use crate::datasets::EventDatasetSelection;

/// A keyframe-bounded decode range: `(start, end_tick)`, where `start` is a
/// full-packet offset relative to the post-header stream, or `None` for the
/// signon baseline.
pub type Segment = (Option<usize>, i32);

/// Number of segments for a parallel pass: the CPU count, overridable via
/// `AWPY_TICK_SEGMENTS` (read fresh so a test can force the serial path with
/// `1`).
fn segment_budget() -> usize {
    std::env::var("AWPY_TICK_SEGMENTS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from))
}

impl Parser {
    fn prepared(&self) -> Result<&PreparedPlayback<Cs2Adapter>> {
        self.prepared_cache.get_or_try_init(|| {
            DemoParser::new(self.data())?.prepare(Cs2Adapter::default(), DEFAULT_TICK_INTERVAL)
        })
    }

    /// A fresh playback run from the cached signon state.
    fn session(&self) -> Result<PlaybackSession<'_, '_, Cs2Adapter>> {
        self.prepared()?.session(DemoParser::new(self.data())?)
    }

    fn session_with_properties(
        &self,
        properties: Option<&PropertyFilter>,
    ) -> Result<PlaybackSession<'_, '_, Cs2Adapter>> {
        match properties {
            Some(properties) => self
                .prepared()?
                .session_with_properties(DemoParser::new(self.data())?, properties.clone()),
            None => self.session(),
        }
    }

    /// Parse send tables from the signon stream.
    pub fn parse_send_tables(&self) -> Result<SerializerContainer> {
        Ok(self.prepared()?.initial_state().serializers().clone())
    }

    /// Parse network class information from the signon stream.
    pub fn parse_class_info(&self) -> Result<ClassInfo> {
        Ok(self.prepared()?.initial_state().class_info().clone())
    }

    /// Parse all initialization data through `DEM_SyncTick`.
    pub fn parse_init(&self) -> Result<Context> {
        Ok(self.prepared()?.initial_state().clone())
    }

    /// Tick ranges are safe only for stable schemas and strictly ordered starts.
    /// The underlying plan collapses to one segment on a clock rewind.
    pub(crate) fn can_segment(&self) -> Result<bool> {
        let budget = segment_budget();
        if budget <= 1 {
            return Ok(false);
        }
        let prepared = self.prepared()?;
        let index = prepared.index();
        Ok(!index.has_schema_changes()
            && prepared.segment_plan(budget).len() > 1
            && index
                .full_packets()
                .windows(2)
                .all(|p| p[0].tick() < p[1].tick()))
    }

    /// Both consumers need the same ordered metadata. A combat pass can
    /// supply the snapshot cache too, without making snapshot-only queries
    /// decode events. Only the event initializer can wait for the snapshot cache.
    pub(crate) fn prepare_snapshot_keyframes(&self, sparse: bool) -> Result<()> {
        self.snapshot_keyframes.get_or_try_init(|| {
            self.inspect_metadata(None, false, sparse)
                .map(|a| a.keyframes)
        })?;
        Ok(())
    }

    pub(crate) fn combat_bootstrap(&self) -> Result<&[GameEvent]> {
        let events = self.combat_bootstrap.get_or_try_init(|| {
            self.dataset_events(&EventDatasetSelection::ALL.legacy_event_names(), false)
        })?;
        Ok(events)
    }

    /// Gather the requested events once in stream order, including messages
    /// on a boundary tick before the full packet that starts its worker.
    pub(crate) fn dataset_events(
        &self,
        names: &HashSet<&str>,
        chat: bool,
    ) -> Result<Vec<GameEvent>> {
        if !chat && names.is_empty() {
            self.prepare_snapshot_keyframes(false)?;
            return Ok(Vec::new());
        }
        let adapter = self.inspect_metadata(Some(names), chat, false)?;
        self.snapshot_keyframes
            .get_or_try_init(|| -> Result<_> { Ok(adapter.keyframes) })?;
        Ok(adapter.tick_events)
    }

    /// Find packet boundaries concurrently, then process metadata commands
    /// in source order. Ordinary packets can update baselines omitted from
    /// later full packets (#552). Events can precede a full packet on its tick.
    fn inspect_metadata(
        &self,
        names: Option<&HashSet<&str>>,
        chat: bool,
        sparse: bool,
    ) -> Result<Cs2Adapter> {
        let prepared = self.prepared()?;
        let budget = segment_budget();
        let cuts: Vec<_> = prepared
            .segment_plan(budget)
            .into_iter()
            .filter_map(|s| s.start_offset())
            .collect();
        let mut session = self.session()?;
        let adapter = session.adapter_mut();
        adapter.metadata_only = true;
        let events = names.is_some();
        adapter.collect_chat = chat;
        if let Some(names) = names {
            adapter.enable_legacy_events(names.iter().copied(), false);
        }
        if self.snapshot_keyframes.get().is_none() {
            // A table snapshot owns its contents. Bound the number of extra
            // copies on long recordings and always retain worker boundaries.
            const SPARSE_SEGMENTS: usize = 128;
            let starts = if sparse {
                prepared
                    .segment_plan(budget.max(SPARSE_SEGMENTS))
                    .into_iter()
                    .filter_map(|s| s.start_offset())
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            adapter.keyframes = cuts
                .iter()
                .copied()
                .chain(starts)
                .map(|o| (o, None))
                .collect();
        }
        let limit = if events {
            usize::MAX
        } else {
            adapter
                .keyframes
                .keys()
                .max()
                .map_or(0, |last| last.saturating_add(1))
        };
        let pieces = prepared.map_segments(budget, |segment| {
            let Some(start) = segment.start_offset().or(prepared.index().stream_start()) else {
                return Ok(Vec::new());
            };
            let end = cuts.partition_point(|&offset| offset <= start);
            let end = cuts.get(end).copied().unwrap_or(usize::MAX).min(limit);
            if end <= start {
                return Ok(Vec::new());
            }
            self.metadata_offsets(start, end, events, chat)
        });
        let mut offsets = Vec::new();
        for piece in pieces {
            offsets.extend(piece?);
        }
        session.inspect_commands(&offsets)
    }

    fn metadata_offsets(
        &self,
        start: usize,
        end: usize,
        events: bool,
        chat: bool,
    ) -> Result<Vec<usize>> {
        use super::{CDemoPacket, ge, svc};
        use pbdems2::{demo::command, packet::PacketMessageIter};
        use prost::Message;
        let parser = DemoParser::new(self.data())?;
        let mut buf = Vec::new();
        let mut offsets = Vec::new();
        for frame in parser.demo().commands_from(start)? {
            let frame = frame?;
            if frame.offset() >= end {
                break;
            }
            match frame.header().cmd {
                command::STOP => break,
                command::FULL_PACKET => offsets.push(frame.offset()),
                command::PACKET | command::SIGNON_PACKET => {
                    frame.decode_body(&mut buf)?;
                    let packet = CDemoPacket::decode(&buf[..])?;
                    for message in
                        PacketMessageIter::new(packet.data.as_deref().unwrap_or_default())
                    {
                        let kind = message?.message_type();
                        if matches!(
                            kind,
                            svc::CREATE_STRING_TABLE | svc::UPDATE_STRING_TABLE | svc::SERVER_INFO
                        ) || (events
                            && matches!(
                                kind,
                                ge::SOURCE1_LEGACY_GAME_EVENT_LIST | ge::SOURCE1_LEGACY_GAME_EVENT
                            ))
                            || (chat
                                && (kind == svc::USER_MESSAGE
                                    || crate::datasets::is_chat_message(kind)))
                        {
                            offsets.push(frame.offset());
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(offsets)
    }

    /// Within a worker range, skip intervals without samples and stop after
    /// the last requested tick in each one. Split only at prepared starts,
    /// so sparse queries never trigger a metadata scan per tick.
    pub(crate) fn snapshot_ranges(
        &self,
        (start, end): Segment,
        requested: impl Fn(i32) -> bool,
    ) -> Result<Vec<Segment>> {
        let index = self.prepared()?.index();
        let packets = index.full_packets();
        let ticks = index.distinct_ticks();
        let first = start.map_or(0, |o| {
            packets.partition_point(|p| p.offset() <= o + HEADER_SIZE)
        });
        let mut from = if first == 0 {
            0
        } else {
            ticks.partition_point(|&t| t < packets[first - 1].tick())
        };
        let mut offset = start;
        let mut ranges = Vec::new();
        let mut finish = |until: i32, next| {
            let to = if until == i32::MAX {
                ticks.len()
            } else {
                ticks.partition_point(|&t| t < until)
            };
            if let Some(&last) = ticks[from..to].iter().rev().find(|&&t| requested(t)) {
                ranges.push((offset, last.saturating_add(1)));
            }
            from = to;
            offset = next;
        };
        for packet in &packets[first..] {
            if packet.tick() >= end {
                break;
            }
            if self
                .snapshot_keyframes
                .get()
                .is_some_and(|keys| keys.contains_key(&packet.offset()))
            {
                finish(packet.tick(), Some(packet.offset() - HEADER_SIZE));
            }
        }
        finish(end, None);
        Ok(ranges)
    }

    /// Dense strides rarely leave an empty interval. Avoid the extra planning
    /// and keyframe restarts for those requests.
    pub(crate) fn sparse_snapshots(
        &self,
        start: i32,
        end: i32,
        count: Option<usize>,
    ) -> Result<bool> {
        let index = self.prepared()?.index();
        let ticks = index.distinct_ticks();
        Ok(ticks.first().is_some_and(|&t| start > t)
            || ticks.last().is_some_and(|&t| end < t)
            || count.is_some_and(|n| n <= (index.full_packets().len() + 1) * 4))
    }

    fn restore_keyframe(
        &self,
        session: &mut PlaybackSession<'_, '_, Cs2Adapter>,
        offset: usize,
        prefetch: bool,
    ) -> Result<()> {
        if let Some(Some((tables, interval))) = self
            .snapshot_keyframes
            .get()
            .and_then(|cache| cache.get(&offset))
        {
            session.restore_keyframe_metadata(tables.clone(), *interval)?;
        } else if prefetch {
            // Direct segment calls, changed worker budgets and schema changes
            // retain the original metadata replay from signon.
            let plan = self.prepared()?.segment_plan(segment_budget());
            session
                .restore_cached_keyframe(offset, plan.iter().filter_map(|s| s.start_offset()))?;
        } else {
            session.restore_cached_keyframe(offset, [])?;
        }
        Ok(())
    }

    /// Parse the demo to a specific tick, restoring the nearest full packet.
    pub fn parse_to_tick(&self, target_tick: i32) -> Result<Context> {
        let mut session = self.session()?;
        if let Some(packet) = self
            .prepared()?
            .index()
            .full_packet_at_or_before(target_tick)
        {
            self.restore_keyframe(&mut session, packet.offset(), false)?;
        }
        session.parse_to_tick(target_tick)
    }

    /// Parse the entire demo, calling a callback once per completed tick.
    pub fn run_to_end<F>(&self, on_tick: F) -> Result<()>
    where
        F: FnMut(&Context),
    {
        self.session()?.run_to_end(on_tick)?;
        Ok(())
    }

    /// Replay every entity while materializing only the selected properties.
    pub fn run_to_end_with_properties<F>(
        &self,
        properties: Option<&PropertyFilter>,
        on_tick: F,
    ) -> Result<()>
    where
        F: FnMut(&Context),
    {
        self.session_with_properties(properties)?
            .run_to_end(on_tick)?;
        Ok(())
    }

    /// Parse the entire demo while materializing only selected entity classes.
    pub fn run_to_end_filtered<F>(&self, class_filter: &HashSet<&str>, on_tick: F) -> Result<()>
    where
        F: FnMut(&Context),
    {
        self.session()?.run_to_end_filtered(class_filter, on_tick)?;
        Ok(())
    }

    /// Parse entities and game events in one filtered pass.
    pub fn run_to_end_with_events_filtered<F>(
        &self,
        class_filter: &HashSet<&str>,
        mut on_tick: F,
    ) -> Result<()>
    where
        F: FnMut(&Context, &[GameEvent]),
    {
        let mut session = self.session()?;
        session.adapter_mut().enable_events();
        session.run_to_end_filtered_with_adapter(class_filter, |state, adapter| {
            on_tick(state, adapter.tick_events());
            adapter.clear_tick_events();
        })?;
        Ok(())
    }

    /// Chat can include messages before entity playback begins.
    pub(crate) fn signon_events(&self) -> Result<Vec<GameEvent>> {
        self.decode_events(None, self.prepared()?.index().stream_start())
    }

    /// Run the requested collectors together after signon.
    pub(crate) fn run_dataset_pass(
        &self,
        classes: &HashSet<&str>,
        event_names: &HashSet<&str>,
        chat: bool,
        properties: Option<&PropertyFilter>,
        mut on_tick: impl FnMut(&Context, &[GameEvent]),
    ) -> Result<()> {
        let mut session = self.session_with_properties(properties)?;
        session.adapter_mut().use_update_lengths = properties.is_some();
        session.adapter_mut().collect_chat = chat;
        if !event_names.is_empty() {
            session
                .adapter_mut()
                .enable_legacy_events(event_names.iter().copied(), false);
        }
        session.run_to_end_filtered_with_adapter(classes, |ctx, adapter| {
            on_tick(ctx, adapter.tick_events());
            adapter.clear_tick_events();
        })?;
        Ok(())
    }

    /// Parse entities and only selected legacy events in one filtered pass.
    ///
    /// Raw event payloads are omitted: callers of this path consume the decoded
    /// legacy key/value pairs and avoid allocating protobuf bytes they will not
    /// use.
    pub(crate) fn run_to_end_with_legacy_events_filtered<F>(
        &self,
        class_filter: &HashSet<&str>,
        event_names: &HashSet<&str>,
        mut on_tick: F,
    ) -> Result<()>
    where
        F: FnMut(&Context, &[GameEvent]),
    {
        self.run_legacy_event_segment(class_filter, event_names, None, None, &mut on_tick)
    }

    fn property_filter(&self, classes: Vec<(&str, Vec<String>)>) -> Result<Option<PropertyFilter>> {
        let prepared = self.prepared()?;
        Ok((!prepared.index().has_schema_changes())
            .then(|| PropertyFilter::for_query(prepared.initial_state().serializers(), classes)))
    }

    /// Compile the fields needed by a tick query. Recordings with a later
    /// schema change use ordinary decoding so a packed key cannot go stale.
    pub fn tick_property_filter(
        &self,
        classes: Vec<(&str, Vec<String>)>,
    ) -> Result<Option<PropertyFilter>> {
        self.property_filter(classes)
    }

    /// Decode entities in a segment and join authoritative events by completed tick.
    /// Events before the full-packet command on its tick still belong to this segment.
    pub(crate) fn run_legacy_event_segment<F>(
        &self,
        class_filter: &HashSet<&str>,
        event_names: &HashSet<&str>,
        properties: Option<&PropertyFilter>,
        segment: Option<Segment>,
        on_tick: F,
    ) -> Result<()>
    where
        F: FnMut(&Context, &[GameEvent]),
    {
        if let Some(range) = segment {
            self.decode_event_range(
                range,
                class_filter,
                properties,
                self.combat_bootstrap()?,
                on_tick,
            )
        } else {
            self.run_dataset_pass(class_filter, event_names, false, properties, on_tick)
        }
    }

    /// Join by completed tick, including messages before a full packet on its tick.
    pub(crate) fn decode_event_range(
        &self,
        (start, end): Segment,
        classes: &HashSet<&str>,
        properties: Option<&PropertyFilter>,
        mut events: &[GameEvent],
        mut observe: impl FnMut(&Context, &[GameEvent]),
    ) -> Result<()> {
        self.decode_segment_with_properties(start, end, classes, properties, |ctx| {
            let tick = ctx.tick();
            if events.first().is_some_and(|e| e.tick < tick) {
                events = &events[events.partition_point(|e| e.tick < tick)..];
            }
            let count = events.iter().take_while(|e| e.tick == tick).count();
            observe(ctx, &events[..count]);
            events = &events[count..];
        })
    }

    /// Byte offsets relative to the post-header stream and ticks of full packets.
    pub fn full_packet_offsets(&self) -> Result<Vec<(usize, i32)>> {
        Ok(self
            .prepared()?
            .index()
            .full_packets()
            .iter()
            .map(|position| (position.offset() - HEADER_SIZE, position.tick()))
            .collect())
    }

    /// Every distinct post-signon tick in ascending stream order.
    pub fn distinct_ticks(&self) -> Result<Vec<i32>> {
        Ok(self.prepared()?.index().distinct_ticks().to_vec())
    }

    /// Decode one segment with the string tables and tick interval preceding its full packet.
    pub fn decode_segment<F>(
        &self,
        start: Option<usize>,
        end_tick: i32,
        class_filter: &HashSet<&str>,
        on_tick: F,
    ) -> Result<()>
    where
        F: FnMut(&Context),
    {
        self.decode_segment_with_properties(start, end_tick, class_filter, None, on_tick)
    }

    /// Decode a segment with a schema-bound property selection and class filter.
    pub fn decode_segment_with_properties<F>(
        &self,
        start: Option<usize>,
        end_tick: i32,
        class_filter: &HashSet<&str>,
        properties: Option<&PropertyFilter>,
        on_tick: F,
    ) -> Result<()>
    where
        F: FnMut(&Context),
    {
        let mut session = self.session_with_properties(properties)?;
        session.adapter_mut().use_update_lengths = properties.is_some();
        let start = start
            .map(|offset| {
                offset
                    .checked_add(HEADER_SIZE)
                    .ok_or_else(|| crate::error::Error::Parse {
                        context: "keyframe offset exceeds demo address space".into(),
                    })
            })
            .transpose()?;
        if let Some(offset) = start {
            self.restore_keyframe(&mut session, offset, true)?;
            session.adapter_mut().local_class_names = true;
        }
        session.decode_segment(start, end_tick, class_filter, on_tick)?;
        Ok(())
    }

    /// Decode a candidate restart with the exact string tables and tick interval
    /// preceding its full packet. The caller checks the projected entity state
    /// against the preceding segment before accepting the rows.
    pub fn decode_player_restart(
        &self,
        start: Option<usize>,
        end: i32,
        classes: &HashSet<&str>,
        properties: &PropertyFilter,
        on_tick: impl FnMut(&Context),
    ) -> Result<()> {
        self.decode_segment_with_properties(start, end, classes, Some(properties), on_tick)
    }

    /// Collect projected rows with one overlapping tick per boundary. Workers
    /// record metadata dependencies as they decode. Replay only the recorded
    /// commands from signon and return None if any worker used different inputs.
    /// The caller verifies the overlapping entity and consumer state.
    pub fn collect_player_restarts<T: Send>(
        &self,
        classes: &HashSet<&str>,
        properties: &PropertyFilter,
        new_part: impl Fn() -> T + Sync,
        collect: impl Fn(&mut T, &Context, Segment) + Sync,
    ) -> Result<Option<Vec<T>>> {
        let mut session = self.session_with_properties(Some(properties))?;
        session.adapter_mut().use_update_lengths = true;
        session.try_audited_segments(
            segment_budget(),
            classes,
            new_part,
            |rows, state, segment| {
                collect(
                    rows,
                    state,
                    (
                        segment.start_offset().map(|o| o - HEADER_SIZE),
                        segment.end_tick(),
                    ),
                );
            },
        )
    }

    /// Collect projected player snapshots, checking decoder state and player-specific
    /// continuity at keyframes. A failed check reruns the collection from signon.
    pub fn collect_player_snapshots<T: Send>(
        &self,
        classes: &HashSet<&str>,
        properties: &PropertyFilter,
        new: impl Fn() -> T + Sync,
        visit: impl Fn(&mut T, i32, &crate::entity::EntityContainer) + Sync,
        continuous: impl Fn(&[T]) -> bool,
    ) -> Result<Vec<T>> {
        let mut session = self.session_with_properties(Some(properties))?;
        session.adapter_mut().use_update_lengths = true;
        session.collect_entity_snapshots(segment_budget(), classes, new, visit, continuous)
    }

    /// Run `f` across keyframe segments on scoped threads and return the
    /// results in tick order.
    ///
    /// `f` gets `None` once, on the calling thread, when `parallel` is false or
    /// the segment budget (see `AWPY_TICK_SEGMENTS`) is 1. Otherwise it gets
    /// each [`Segment`]: the first from the signon baseline, the rest
    /// cold-restarting at evenly spaced full packets.
    pub fn map_segments<T: Send>(
        &self,
        parallel: bool,
        f: impl Fn(Option<Segment>) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        let budget = if parallel { segment_budget() } else { 1 };
        if budget <= 1 {
            return Ok(vec![f(None)?]);
        }
        self.prepared()?
            .map_segments(budget, |s| {
                f(Some((
                    s.start_offset().map(|o| o - HEADER_SIZE),
                    s.end_tick(),
                )))
            })
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::command::{dem, ge, svc};
    use awpy_proto::proto::CsvcMsgUpdateStringTable;
    use awpy_proto::proto::{
        CDemoClassInfo, CDemoFullPacket, CDemoPacket, CDemoSendTables, CMsgSource1LegacyGameEvent,
        CMsgSource1LegacyGameEventList, CsvcMsgCreateStringTable, EDemoCommands,
        c_msg_source1_legacy_game_event::KeyT,
        c_msg_source1_legacy_game_event_list::{DescriptorT, KeyT as DescriptorKey},
    };
    use prost::Message;

    fn varint(mut value: u64, bytes: &mut Vec<u8>) {
        while value >= 128 {
            bytes.push(value as u8 | 128);
            value >>= 7;
        }
        bytes.push(value as u8);
    }

    fn command(bytes: &mut Vec<u8>, kind: i32, tick: i32, body: &[u8]) {
        for value in [kind as u32 as u64, tick as u32 as u64, body.len() as u64] {
            varint(value, bytes);
        }
        bytes.extend_from_slice(body);
    }

    /// Append the low `count` bits of `value`, least significant first.
    fn write_bits(bits: &mut Vec<bool>, value: u64, count: usize) {
        bits.extend((0..count).map(|i| (value >> i) & 1 != 0));
    }

    fn pack_bits(bits: &[bool]) -> Vec<u8> {
        let mut bytes = vec![0; bits.len().div_ceil(8)];
        for (i, &bit) in bits.iter().enumerate() {
            bytes[i / 8] |= u8::from(bit) << (i % 8);
        }
        bytes
    }

    fn packet(kind: u32, body: &[u8]) -> Vec<u8> {
        packet_messages(&[(kind, body)])
    }

    fn packet_messages(messages: &[(u32, &[u8])]) -> Vec<u8> {
        let mut bits = Vec::new();
        for &(kind, body) in messages {
            // A `ubitvar` message type: a 2-bit width tag over the low nibble, then the rest.
            let (tag, extra) = match kind {
                0..16 => (0, 0),
                16..256 => (16, 4),
                256..4096 => (32, 8),
                _ => (48, 28),
            };
            write_bits(&mut bits, u64::from((kind & 15) | tag), 6);
            write_bits(&mut bits, u64::from(kind >> 4), extra);
            let mut length = Vec::new();
            varint(body.len() as u64, &mut length);
            for &byte in length.iter().chain(body) {
                write_bits(&mut bits, u64::from(byte), 8);
            }
        }
        CDemoPacket {
            data: Some(pack_bits(&bits)),
        }
        .encode_to_vec()
    }

    fn event(label: &str) -> Vec<u8> {
        packet(
            ge::SOURCE1_LEGACY_GAME_EVENT,
            &CMsgSource1LegacyGameEvent {
                eventid: Some(7),
                keys: vec![KeyT {
                    r#type: Some(1),
                    val_string: Some(label.into()),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .encode_to_vec(),
        )
    }

    fn fixture(malformed_entities: bool) -> Parser {
        let mut bytes = b"PBDEMS2\0".to_vec();
        bytes.resize(16, 0);
        command(
            &mut bytes,
            EDemoCommands::DemSendTables as i32,
            -1,
            &CDemoSendTables {
                data: Some(vec![0]),
            }
            .encode_to_vec(),
        );
        command(
            &mut bytes,
            EDemoCommands::DemClassInfo as i32,
            -1,
            &CDemoClassInfo {
                classes: vec![awpy_proto::proto::c_demo_class_info::ClassT {
                    class_id: Some(12),
                    network_name: Some("CTest".into()),
                    ..Default::default()
                }],
            }
            .encode_to_vec(),
        );
        let descriptors = CMsgSource1LegacyGameEventList {
            descriptors: vec![DescriptorT {
                eventid: Some(7),
                name: Some("weapon_fire".into()),
                keys: vec![DescriptorKey {
                    r#type: Some(1),
                    name: Some("weapon".into()),
                }],
            }],
        };
        command(
            &mut bytes,
            dem::SIGNON_PACKET,
            -1,
            &packet(
                ge::SOURCE1_LEGACY_GAME_EVENT_LIST,
                &descriptors.encode_to_vec(),
            ),
        );
        command(&mut bytes, EDemoCommands::DemSyncTick as i32, 0, &[]);
        let table = CsvcMsgCreateStringTable {
            name: Some("instancebaseline".into()),
            num_entries: Some(0),
            user_data_fixed_size: Some(true),
            user_data_size: Some(1),
            user_data_size_bits: Some(8),
            ..Default::default()
        };
        command(
            &mut bytes,
            dem::PACKET,
            5,
            &packet(svc::CREATE_STRING_TABLE, &table.encode_to_vec()),
        );
        let mut bits = vec![true, true, false]; // next index, name, no history
        for &byte in b"12\0" {
            write_bits(&mut bits, u64::from(byte), 8);
        }
        bits.push(true); // user data
        write_bits(&mut bits, 171, 8);
        let update = CsvcMsgUpdateStringTable {
            table_id: Some(0),
            num_changed_entries: Some(1),
            string_data: Some(pack_bits(&bits)),
        };
        command(
            &mut bytes,
            dem::PACKET,
            7,
            &packet(svc::UPDATE_STRING_TABLE, &update.encode_to_vec()),
        );
        if malformed_entities {
            command(
                &mut bytes,
                dem::PACKET,
                8,
                &packet(svc::PACKET_ENTITIES, &[128]),
            );
        }
        let full = CDemoFullPacket {
            packet: Some(CDemoPacket {
                data: Some(Vec::new()),
            }),
            ..Default::default()
        }
        .encode_to_vec();
        command(&mut bytes, dem::FULL_PACKET, 10, &full);
        command(&mut bytes, dem::PACKET, 20, &event("before"));
        command(&mut bytes, dem::FULL_PACKET, 20, &full);
        command(&mut bytes, dem::PACKET, 20, &event("after"));
        command(&mut bytes, dem::FULL_PACKET, 30, &full);
        command(&mut bytes, dem::PACKET, 31, &event("last"));
        command(&mut bytes, dem::STOP, 32, &[]);
        Parser::from_bytes(bytes)
    }

    #[test]
    fn metadata_preparation_skips_entity_payloads() {
        assert!(fixture(true).combat_bootstrap().is_ok());
    }

    /// Decode the fixture's second keyframe segment.
    fn decode_second_segment(on_tick: impl FnMut(&Context, &[GameEvent])) {
        let parser = fixture(false);
        let start = parser.full_packet_offsets().unwrap()[1].0;
        let names = EventDatasetSelection::ALL.legacy_event_names();
        let segment = Some((Some(start), i32::MAX));
        parser
            .run_legacy_event_segment(&Default::default(), &names, None, segment, on_tick)
            .unwrap();
    }

    #[test]
    fn parallel_segments_restore_string_tables_created_after_signon() {
        let mut restored = false;
        decode_second_segment(|ctx, _| {
            restored = ctx.string_tables().find_table("instancebaseline").is_some();
        });
        assert!(restored);
    }

    #[test]
    fn parallel_segments_restore_late_class_baselines() {
        let mut baseline = None;
        decode_second_segment(|ctx, _| {
            baseline = ctx
                .string_tables()
                .instance_baseline(12)
                .map(<[u8]>::to_vec);
        });
        assert_eq!(baseline, Some(vec![171]));
    }

    #[test]
    fn sparse_verification_rejects_a_baseline_missing_after_a_cold_restart() {
        let mut bytes = fixture(false).data().to_vec();
        bytes.truncate(bytes.len() - 3);
        // An entity message observes the baseline without changing any player
        // rows. The late table update is visible only to the continuous worker.
        command(
            &mut bytes,
            dem::PACKET,
            31,
            &packet(svc::PACKET_ENTITIES, &[]),
        );
        command(&mut bytes, dem::STOP, 32, &[]);
        let parser = Parser::from_bytes(bytes);
        let collect = |workers| {
            parser
                .session()
                .unwrap()
                .try_audited_segments(workers, &HashSet::from(["CTest"]), || (), |_, _, _| {})
                .unwrap()
        };
        assert!(collect(1).is_some());
        assert!(collect(4).is_none());
    }

    #[test]
    fn sparse_verification_distinguishes_entity_reads_within_one_command() {
        use awpy_proto::proto::CsvcMsgServerInfo;
        let mut bytes = fixture(false).data().to_vec();
        bytes.truncate(bytes.len() - 3);
        let timing = CsvcMsgServerInfo {
            tick_interval: Some(1.0 / 128.0),
            ..Default::default()
        }
        .encode_to_vec();
        command(
            &mut bytes,
            dem::PACKET,
            31,
            &packet_messages(&[
                (svc::PACKET_ENTITIES, &[]),
                (svc::SERVER_INFO, &timing),
                (svc::PACKET_ENTITIES, &[]),
            ]),
        );
        command(&mut bytes, dem::STOP, 32, &[]);
        let parser = Parser::from_bytes(bytes);
        let parts = parser
            .session()
            .unwrap()
            .try_audited_segments(4, &HashSet::new(), || (), |_, _, _| {})
            .unwrap()
            .unwrap();
        assert_eq!(parts.len(), 4);
    }

    #[test]
    fn snapshot_segment_inherits_the_baseline_missing_from_its_full_packet() {
        let parser = fixture(false);
        let start = parser.full_packet_offsets().unwrap()[1].0;
        let mut baseline = None;
        parser
            .decode_segment(Some(start), 30, &HashSet::new(), |state| {
                baseline = state
                    .string_tables()
                    .instance_baseline(12)
                    .map(<[u8]>::to_vec);
            })
            .unwrap();
        assert_eq!(baseline, Some(vec![171]));
    }

    #[test]
    fn snapshot_seek_inherits_the_baseline_missing_from_its_full_packet() {
        let state = fixture(false).parse_to_tick(20).unwrap();
        assert_eq!(
            state.string_tables().instance_baseline(12),
            Some(&[171][..])
        );
    }

    #[test]
    fn player_restarts_restore_a_baseline_created_after_signon() {
        let parser = fixture(false);
        let start = parser.full_packet_offsets().unwrap()[1].0;
        let properties = parser.tick_property_filter(Vec::new()).unwrap().unwrap();
        let mut baseline = None;
        parser
            .decode_player_restart(
                Some(start),
                i32::MAX,
                &HashSet::new(),
                &properties,
                |state| {
                    baseline = state
                        .string_tables()
                        .instance_baseline(12)
                        .map(<[u8]>::to_vec);
                },
            )
            .unwrap();
        assert_eq!(baseline, Some(vec![171]));
    }

    #[test]
    fn events_before_a_keyframe_on_its_tick_keep_source_order() {
        let mut labels = Vec::new();
        decode_second_segment(|_, events| {
            labels.extend(events.iter().map(|event| event.keys[0].1.clone()));
        });
        assert_eq!(labels, ["before", "after", "last"]);
    }

    #[test]
    fn later_schema_commands_disable_property_filtering() {
        let mut bytes = fixture(false).data().to_vec();
        bytes.truncate(bytes.len() - 3); // Replace the fixture's final stop command.
        command(&mut bytes, pbdems2::demo::command::SEND_TABLES, 30, &[]);
        command(&mut bytes, dem::STOP, 31, &[]);
        let parser = Parser::from_bytes(bytes);
        assert!(
            parser
                .property_filter(vec![("missing", Vec::new())])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn unselected_event_datasets_remain_empty_in_parallel_collection() {
        let parser = fixture(false);
        let selection = EventDatasetSelection {
            kills: true,
            ..Default::default()
        };
        let part = parser.event_datasets_selected(selection).unwrap();
        assert!(part.shots.is_empty());
    }
}

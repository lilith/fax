use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use fax::encoder::Encoder;
use fax::unified::{
    decode, Color, DecodeOptions, Decoder, EncodingMode, Error, Limits, StopCheck, StopReason,
};
use fax::VecWriter;

fn countdown_stop(checks_before_stop: usize, reason: StopReason) -> StopCheck {
    let remaining = Arc::new(AtomicUsize::new(checks_before_stop));
    StopCheck::new(move || {
        let mut current = remaining.load(Ordering::Relaxed);
        loop {
            if current == 0 {
                return Err(reason);
            }
            match remaining.compare_exchange_weak(
                current,
                current - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(next) => current = next,
            }
        }
    })
}

fn encode_g4_rows(rows: &[Vec<Color>], width: u32) -> Vec<u8> {
    let mut enc = Encoder::new(VecWriter::new());
    for row in rows {
        enc.encode_line(row.iter().copied(), width).unwrap();
    }
    enc.finish().unwrap().finish()
}

#[test]
fn stop_check_layout_traits_and_constructors() {
    fn assert_send_sync_clone<T: Send + Sync + Clone + std::fmt::Debug>() {}
    assert_send_sync_clone::<StopCheck>();

    // Niche-optimized Option<Arc<dyn Fn>> is 2 pointers wide.
    assert_eq!(
        std::mem::size_of::<StopCheck>(),
        2 * std::mem::size_of::<usize>()
    );

    const NONE: StopCheck = StopCheck::none();
    assert!(!NONE.may_stop());
    assert_eq!(NONE.check(), Ok(()));

    let maybe_none = StopCheck::maybe(None::<fn() -> Result<(), StopReason>>);
    assert!(!maybe_none.may_stop());
    assert_eq!(maybe_none.check(), Ok(()));

    let maybe_flag_none = StopCheck::maybe_flag(None::<fn() -> bool>);
    assert!(!maybe_flag_none.may_stop());

    let flag = Arc::new(AtomicBool::new(false));
    let stop = StopCheck::from_atomic(flag.clone());
    let cloned = stop.clone();
    assert!(stop.may_stop());
    assert_eq!(cloned.check(), Ok(()));
    flag.store(true, Ordering::Relaxed);
    assert_eq!(stop.check(), Err(StopReason::Cancelled));
    assert_eq!(cloned.check(), Err(StopReason::Cancelled));

    let maybe_timed_out = StopCheck::maybe(Some(|| Err(StopReason::TimedOut)));
    assert!(maybe_timed_out.may_stop());
    assert_eq!(maybe_timed_out.check(), Err(StopReason::TimedOut));

    let maybe_flag = StopCheck::maybe_flag(Some(|| true));
    assert_eq!(maybe_flag.check(), Err(StopReason::Cancelled));
}

#[test]
fn stop_none_matches_regular_decode() {
    let rows = vec![
        vec![Color::White, Color::Black, Color::White, Color::Black],
        vec![Color::Black, Color::Black, Color::White, Color::White],
        vec![Color::White; 4],
    ];
    let data = encode_g4_rows(&rows, 4);
    let opts = DecodeOptions::pdf(-1, 4).with_stop(StopCheck::none());
    let mut out = Vec::new();
    decode(data.iter().copied(), opts, |t| out.push(t.to_vec())).unwrap();
    assert_eq!(out, vec![vec![1, 2, 3], vec![0, 2], vec![]]);
}

#[test]
fn cancels_immediately_before_pulling_any_bytes() {
    let data = encode_g4_rows(&vec![vec![Color::White; 8]; 4], 8);
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let opts = DecodeOptions::pdf(-1, 8).with_stop(StopCheck::new(move || Err(reason)));
        let mut pulled = 0usize;
        let mut emitted = 0usize;
        let err = decode(data.iter().copied().inspect(|_| pulled += 1), opts, |_| {
            emitted += 1
        })
        .unwrap_err();
        assert_eq!(pulled, 0);
        assert_eq!(emitted, 0);
        assert!(matches!(err, Error::Stopped(r) if r == reason));
    }
}

#[test]
fn cancels_mid_image_in_callback_and_preserves_decoder_state() {
    let rows = vec![
        vec![Color::White, Color::White, Color::Black, Color::Black],
        vec![Color::Black, Color::Black, Color::White, Color::White],
        vec![Color::White, Color::Black, Color::White, Color::Black],
        vec![Color::Black; 4],
    ];
    let data = encode_g4_rows(&rows, 4);

    // Callback cancellation via decode stops cleanly after row 2.
    let flag = Arc::new(AtomicBool::new(false));
    let opts = DecodeOptions::pdf(-1, 4).with_stop(StopCheck::from_atomic(flag.clone()));
    let mut seen = Vec::new();
    let err = decode(data.iter().copied(), opts, |t| {
        seen.push(t.to_vec());
        if seen.len() == 2 {
            flag.store(true, Ordering::Relaxed);
        }
    })
    .unwrap_err();
    assert!(matches!(err, Error::Stopped(StopReason::Cancelled)));
    assert_eq!(seen, vec![vec![2], vec![0, 2]]);

    // Streaming next_row keeps the last committed row intact and latches Stopped.
    let timed_out = Arc::new(AtomicBool::new(false));
    let timed_out_clone = timed_out.clone();
    let opts2 = DecodeOptions::pdf(-1, 4).with_stop(StopCheck::new(move || {
        if timed_out_clone.load(Ordering::Relaxed) {
            Err(StopReason::TimedOut)
        } else {
            Ok(())
        }
    }));
    let mut dec = Decoder::new(data.iter().copied().map(Ok::<u8, Infallible>), opts2).unwrap();
    assert_eq!(dec.next_row().unwrap().unwrap().transitions(), &[2]);
    timed_out.store(true, Ordering::Relaxed);
    let err2 = dec.next_row().unwrap_err();
    assert!(matches!(err2, Error::Stopped(StopReason::TimedOut)));
    assert_eq!(dec.transitions(), &[2]);
    assert_eq!(dec.lines_decoded(), 1);

    // Even if the flag is cleared again, the decoder remains latched in Stopped.
    timed_out.store(false, Ordering::Relaxed);
    assert!(matches!(
        dec.next_row(),
        Err(Error::Stopped(StopReason::TimedOut))
    ));
    assert_eq!(dec.transitions(), &[2]);
    assert_eq!(dec.lines_decoded(), 1);
}

#[test]
fn cancels_inside_single_large_1d_and_2d_scanlines() {
    // 1D: 12,000 alternating 1-pixel runs (> 10 KiB compressed) — must stop
    // inside a single row at the 4,096-byte check stride without reading all input.
    let mut bits = Vec::new();
    for _ in 0..12_000 {
        bits.extend_from_slice(&[0, 0, 0, 1, 1, 1, 0, 1, 0]);
    }
    let mut bytes_1d = Vec::with_capacity(bits.len() / 8 + 1);
    let mut cur = 0u8;
    let mut n = 0u8;
    for b in bits {
        cur = (cur << 1) | b;
        n += 1;
        if n == 8 {
            bytes_1d.push(cur);
            cur = 0;
            n = 0;
        }
    }
    if n > 0 {
        bytes_1d.push(cur << (8 - n));
    }
    assert!(bytes_1d.len() > 10_000);

    // Allow Decoder::new check (1) + row-entry check (1), stop on the first
    // 4,096-byte reader check inside the scanline.
    let opts_1d = DecodeOptions::new(EncodingMode::Group3_1D, 24_000)
        .with_height(1)
        .with_end_of_line(false)
        .with_limits(Some(Limits::unbounded()))
        .with_stop(countdown_stop(2, StopReason::Cancelled));

    let mut dec_1d =
        Decoder::new(bytes_1d.iter().copied().map(Ok::<u8, Infallible>), opts_1d).unwrap();
    let err_1d = dec_1d.next_row().unwrap_err();
    assert!(matches!(err_1d, Error::Stopped(StopReason::Cancelled)));
    assert_eq!(dec_1d.bytes_loaded(), 4096);

    // 2D (Group 4): single wide alternating row spanning > 8 KiB.
    let wide_row: Vec<Color> = (0..16_000)
        .map(|i| {
            if i % 2 == 0 {
                Color::White
            } else {
                Color::Black
            }
        })
        .collect();
    let bytes_2d = encode_g4_rows(&[wide_row], 16_000);
    assert!(bytes_2d.len() > 8_192);

    let opts_2d = DecodeOptions::pdf(-1, 16_000).with_stop(countdown_stop(2, StopReason::TimedOut));

    let mut dec_2d =
        Decoder::new(bytes_2d.iter().copied().map(Ok::<u8, Infallible>), opts_2d).unwrap();
    let err_2d = dec_2d.next_row().unwrap_err();
    assert!(matches!(err_2d, Error::Stopped(StopReason::TimedOut)));
    assert_eq!(dec_2d.bytes_loaded(), 4096);

    // Latched terminal stopped state prevents mid-row desync on retry.
    assert!(matches!(
        dec_2d.next_row(),
        Err(Error::Stopped(StopReason::TimedOut))
    ));
    assert_eq!(dec_2d.bytes_loaded(), 4096);
    assert_eq!(dec_2d.lines_decoded(), 0);
}

#[test]
fn cancels_during_long_damaged_row_resync_without_swallowing_stop() {
    let mut data = vec![0x00, 0x1F];
    data.resize(10_000, 0xFF);

    let opts = DecodeOptions::pdf(0, 8)
        .with_end_of_line(true)
        .with_damaged_rows_before_error(5)
        .with_stop(countdown_stop(2, StopReason::Cancelled));

    let mut dec = Decoder::new(data.iter().copied().map(Ok::<u8, Infallible>), opts).unwrap();
    let err = dec.next_row().unwrap_err();
    assert!(matches!(err, Error::Stopped(StopReason::Cancelled)));
    assert_eq!(dec.bytes_loaded(), 4096);
    assert_eq!(dec.damaged_rows(), 0);
}

#[test]
fn stop_reason_converts_and_displays() {
    let err: Error<Infallible> = StopReason::TimedOut.into();
    assert!(matches!(err, Error::Stopped(StopReason::TimedOut)));
    assert_eq!(format!("{}", err), "operation timed out");
    let err2: Error<Infallible> = StopReason::Cancelled.into();
    assert_eq!(format!("{}", err2), "operation cancelled");
}

#[test]
fn borrowed_stop_reaches_slice_and_iterator_refills() {
    let encoded = fax::encoder::encode_packed(
        &[0x55; 2000],
        1,
        fax::encoder::EncodeOptions::tiff_group4(16_000),
    )
    .unwrap();
    assert!(encoded.len() > 4096);
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let calls = AtomicUsize::new(0);
        // One-shot failure after construction and row entry. Neither the
        // callback nor its stack-local state needs an Arc or a static lifetime.
        let check = || {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            if n == 2 {
                Err(reason)
            } else {
                Ok(())
            }
        };
        let options = DecodeOptions::tiff_group4(16_000, 1)
            .with_limits(None)
            .with_borrowed_stop(&check)
            .with_msb_first(true);
        let mut slice = Decoder::from_slice(&encoded, options.clone()).unwrap();
        for _ in 0..2 {
            assert!(matches!(slice.next_row(), Err(Error::Stopped(r)) if r == reason));
            assert_eq!(slice.bytes_loaded(), 4096);
            assert_eq!(slice.lines_decoded(), 0);
        }
        assert_eq!(calls.swap(0, Ordering::Relaxed), 3);
        let mut iter =
            Decoder::new(encoded.iter().copied().map(Ok::<_, Infallible>), options).unwrap();
        assert!(matches!(iter.next_row(), Err(Error::Stopped(r)) if r == reason));
        assert_eq!(iter.bytes_loaded(), 4096);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }
}

#[test]
fn borrowed_job_can_stop_before_input_and_at_encoder_finish() {
    use fax::encoder::{encode_packed, EncodeError, EncodeOptions, Group4Encoder};
    use fax::unified::decode_slice;
    for reason in [StopReason::Cancelled, StopReason::TimedOut] {
        let flag = AtomicBool::new(false);
        let check = || {
            if flag.load(Ordering::Relaxed) {
                Err(reason)
            } else {
                Ok(())
            }
        };
        let job: &dyn fax::unified::Stop = &check;
        let options = EncodeOptions::tiff_group4(8)
            .with_borrowed_stop(job)
            .with_msb_first(true);
        let data = encode_packed(&[0xaa, 0x55], 2, options.clone()).unwrap();
        let mut enc = Group4Encoder::with_buffer(vec![42], options.clone()).unwrap();
        enc.encode_packed_row(&[0xaa]).unwrap();
        let mut rows = 0;
        let decode_opts = DecodeOptions::tiff_group4(8, 2).with_borrowed_stop(job);
        let result = decode_slice(&data, decode_opts.clone(), |_| {
            rows += 1;
            flag.store(true, Ordering::Relaxed);
        });
        assert!(matches!(result, Err(Error::Stopped(r)) if r == reason));
        assert_eq!(rows, 1);
        let input =
            std::iter::from_fn(|| -> Option<u8> { panic!("input pulled after cancellation") });
        let result = decode(input, decode_opts, |_| panic!("unexpected row"));
        assert!(matches!(result, Err(Error::Stopped(r)) if r == reason));
        assert_eq!(
            encode_packed(&[0], 1, options),
            Err(EncodeError::Stopped(reason))
        );
        let (buf, err) = enc.try_finish().unwrap_err();
        assert_eq!(err, EncodeError::Stopped(reason));
        assert_eq!(buf[0], 42);
    }
}

#[test]
fn owned_handle_can_be_borrowed_and_reused() {
    use fax::encoder::{encode_packed, EncodeError, EncodeOptions};
    use fax::unified::decode_slice;
    let stop = StopCheck::new(|| Err(StopReason::TimedOut));
    let opts = DecodeOptions::pdf(-1, 8).with_borrowed_stop(&stop);
    assert!(matches!(
        decode_slice(&[], opts, |_| unreachable!()),
        Err(Error::Stopped(StopReason::TimedOut))
    ));
    assert_eq!(
        encode_packed(&[0], 1, EncodeOptions::pdf(8).with_borrowed_stop(&stop)),
        Err(EncodeError::Stopped(StopReason::TimedOut))
    );
    let owned: DecodeOptions = DecodeOptions::pdf(-1, 8).with_stop(stop);
    assert_eq!(owned.stop().check(), Err(StopReason::TimedOut));
    assert!(!DecodeOptions::pdf(-1, 8)
        .with_borrowed_stop(&StopCheck::none())
        .stop()
        .may_stop());
}

#[test]
fn different_checks_share_one_codec_type() {
    use fax::encoder::{EncodeOptions, Group4Encoder};
    let flag = AtomicBool::new(false);
    let cancel = || {
        if flag.load(Ordering::Relaxed) {
            Err(StopReason::Cancelled)
        } else {
            Ok(())
        }
    };
    let timeout = || {
        if flag.load(Ordering::Relaxed) {
            Err(StopReason::TimedOut)
        } else {
            Ok(())
        }
    };
    let decode: DecodeOptions<'static> = DecodeOptions::tiff_group4(8, 1);
    let encode: EncodeOptions<'static> = EncodeOptions::tiff_group4(8);
    let decoders = [
        Decoder::from_slice(&[0xff], decode.clone().with_borrowed_stop(&cancel)).unwrap(),
        Decoder::from_slice(&[0xff], decode.clone().with_borrowed_stop(&timeout)).unwrap(),
        Decoder::from_slice(&[0xff], decode).unwrap(),
    ];
    let encoders = [
        Group4Encoder::new(encode.clone().with_borrowed_stop(&cancel)).unwrap(),
        Group4Encoder::new(encode.clone().with_borrowed_stop(&timeout)).unwrap(),
        Group4Encoder::new(encode).unwrap(),
    ];
    flag.store(true, Ordering::Relaxed);
    let reasons = [
        Err(StopReason::Cancelled),
        Err(StopReason::TimedOut),
        Ok(()),
    ];
    for ((mut decoder, mut encoder), expected) in
        IntoIterator::into_iter(decoders).zip(encoders).zip(reasons)
    {
        assert_eq!(decoder.options().stop().check(), expected);
        let decoded = decoder.next_row().map(|row| assert!(row.is_some()));
        assert_eq!(
            decoded.map_err(|e| match e {
                Error::Stopped(r) => r,
                _ => panic!("unexpected error"),
            }),
            expected
        );
        assert_eq!(
            encoder.encode_packed_row(&[0]),
            expected.map_err(fax::encoder::EncodeError::Stopped)
        );
    }
}

//! Copy milestones: 1, 2, 5, 10, 20, 50, 100 full copies given away, and on in the same steps
//! without an end. The engine marks them (`Seed::copy_marks`), the window draws the road to the
//! next one; both count them here.

use crate::store::{CopyMark, Seed};

/// The last milestone of versions up to 2.3, which stopped there.
const ONCE_LAST: u32 = 1000;

/// The milestones from the first copy on, as far as `u32` counts.
pub fn copy_milestones() -> impl Iterator<Item = u32> {
    (0..=u32::MAX.ilog10())
        .flat_map(|e| [1u32, 2, 5].map(|k| k.checked_mul(10u32.pow(e))))
        .flatten()
}

/// The milestones past [`ONCE_LAST`] that `seed` had behind it when an older version, which did
/// not mark them, last ran: marked without a date, and no event tells of them as news.
pub(crate) fn mark_long_passed(seed: &mut Seed, selected_bytes: u64) {
    let total = seed.uploaded_total.checked_div(selected_bytes).unwrap_or(0);
    for copies in copy_milestones()
        .skip_while(|&m| m <= ONCE_LAST)
        .take_while(|&m| u64::from(m) <= total)
    {
        if !seed.copy_marks.iter().any(|mark| mark.copies == copies) {
            seed.copy_marks.push(CopyMark {
                copies,
                at_unix: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_milestones_go_on_in_steps_of_one_two_five() {
        let first: Vec<u32> = copy_milestones().take(14).collect();
        assert_eq!(
            first,
            [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000, 10_000, 20_000]
        );
        assert_eq!(copy_milestones().last(), Some(2_000_000_000));
    }

    #[test]
    fn what_an_older_version_passed_unmarked_is_marked_without_a_date() {
        let old = |copies| CopyMark {
            copies,
            at_unix: Some(7),
        };
        let mut seed = Seed {
            uploaded_total: 5_300 * 100,
            copy_marks_since: Some(1),
            copy_marks: vec![old(500), old(1000)],
            ..Seed::default()
        };
        mark_long_passed(&mut seed, 100);
        let late = |copies| CopyMark {
            copies,
            at_unix: None,
        };
        assert_eq!(
            seed.copy_marks,
            [old(500), old(1000), late(2000), late(5000)]
        );
        // Once more changes nothing; nor does a torrent that is not there yet.
        let was = seed.copy_marks.clone();
        mark_long_passed(&mut seed, 100);
        assert_eq!(seed.copy_marks, was);
        let mut young = Seed {
            uploaded_total: 1_900 * 100,
            ..Seed::default()
        };
        mark_long_passed(&mut young, 100);
        assert!(young.copy_marks.is_empty());
    }
}

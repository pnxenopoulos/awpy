//! Compare the indexed query to the public linear lookup on the same polygons.
use awpy::{Nav, NavArea};

fn square(id: u32, x: f32, y: f32, z: f32) -> NavArea {
    NavArea {
        area_id: id,
        hull_index: 0,
        dynamic_attribute_flags: 0,
        corners: vec![
            [x, y, z],
            [x + 1., y, z],
            [x + 1., y + 1., z],
            [x, y + 1., z],
        ],
        connections: vec![],
        ladders_above: vec![],
        ladders_below: vec![],
    }
}

#[test]
fn grid_preserves_edges_heights_and_file_order() {
    let mut areas: Vec<_> = (0..256)
        .map(|i| square(100 + i, (i % 16) as f32, (i / 16) as f32, 0.))
        .collect();
    areas.push(square(1, 3., 4., 10.));
    let nav = Nav::from_areas(areas);
    let mut points = vec![
        [3.5, 4.5, 5.],
        [3.5, 4.5, 6.],
        [-f32::MAX, 1., 0.],
        [0., f32::NAN, 0.],
    ];
    for i in 0..=32 {
        for j in 0..=32 {
            points.push([i as f32 / 2., j as f32 / 2., 0.]);
        }
    }
    let expected = points.iter().map(|&p| nav.find_area(p)).collect::<Vec<_>>();
    assert_eq!(&expected[..2], &[Some(167), Some(1)]);
    assert_eq!(nav.indexed().find_areas(&points), expected);
    assert_eq!(nav.into_indexed().find_areas(&points), expected);
}

#[test]
fn empty_and_highly_overlapping_meshes_keep_linear_semantics() {
    assert_eq!(Nav::from_areas(vec![]).indexed().find_area([0.; 3]), None);
    let nav = Nav::from_areas((0..100).map(|i| square(i, 0., 0., i as f32)).collect());
    let index = nav.indexed();
    for z in [0., 27., 69.5, 99., 1000.] {
        let point = [0.25, 0.75, z];
        assert_eq!(index.find_area(point), nav.find_area(point));
    }
}

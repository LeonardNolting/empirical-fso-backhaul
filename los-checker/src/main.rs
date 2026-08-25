use crate::cli::Args;
use crate::curvature::curvature_drop;
use crate::nodes::{read_nodes, Node};
use crate::ray::Ray3;
use crate::tile_rays::par_tile_rays_for_tile;
use crate::tiles::download::{check_tile_availability, delete_partial_tiles, download_tiles};
use crate::tiles::{load_tile, TileRegion};
use crate::transform::TileSpacePositionAcrossTiles;
use clap::Parser;
use indicatif::*;
use itertools::Itertools;
use rand::distr::{Bernoulli, Distribution, StandardUniform, Uniform};
use rand::rngs::SmallRng;
use rand::{make_rng, Rng, RngExt};
use rayon::iter::ParallelIterator;
use rayon::prelude::IntoParallelRefIterator;
use std::f64::consts::TAU;
use std::fs::File;
use std::io;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::fs::create_dir_all;

pub mod cli;
pub mod curvature;
pub mod intersection;
pub mod map;
pub mod nodes;
pub mod ray;
pub mod tile;
pub mod tile_rays;
pub mod tiles;
pub mod transform;
pub mod traversal;

pub fn node_ray(first_node: Node, second_node: Node, max_length_km: f64) -> Option<Ray3<f64>> {
    if !first_node.active && !second_node.active {
        return None;
    }

    let first_position: TileSpacePositionAcrossTiles = first_node.position().into();
    let second_position: TileSpacePositionAcrossTiles = second_node.position().into();

    let distance_squared = (first_position.x - second_position.x)
        * (first_position.x - second_position.x)
        + (first_position.y - second_position.y) * (first_position.y - second_position.y);

    if distance_squared > max_length_km * max_length_km {
        return None;
    }

    Some(Ray3 {
        start_x: first_position.x,
        start_y: first_position.y,
        start_z: first_node.z,
        diff_x: second_position.x - first_position.x,
        diff_y: second_position.y - first_position.y,
        diff_z: second_node.z - first_node.z,
    })
}

pub fn node_pairs(nodes: &[Node]) -> impl Iterator<Item = (Node, Node)> {
    nodes
        .iter()
        .enumerate()
        .flat_map(move |(first_node_index, &first_node)| {
            nodes[..first_node_index]
                .iter()
                .map(move |&second_node| (first_node, second_node))
        })
}

pub fn node_rays(nodes: &[Node], max_length_km: f64) -> impl Iterator<Item = Ray3<f64>> {
    node_pairs(nodes).filter_map(move |(first_node, second_node)| {
        node_ray(first_node, second_node, max_length_km)
    })
}

pub fn node_index_pairs(nodes: &[Node]) -> impl Iterator<Item = (usize, usize)> {
    (0..nodes.len()).flat_map(move |first_node_index| {
        (0..first_node_index).map(move |second_node_index| (first_node_index, second_node_index))
    })
}

pub fn node_ray_node_indices(
    nodes: &[Node],
    max_length_km: f64,
) -> impl Iterator<Item = (usize, usize)> {
    node_index_pairs(nodes).filter_map(move |(first_node_index, second_node_index)| {
        let first_node = nodes[first_node_index];
        let second_node = nodes[second_node_index];
        if node_ray(first_node, second_node, max_length_km).is_some() {
            Some((first_node_index, second_node_index))
        } else {
            None
        }
    })
}

fn wobble_nodes(
    nodes: &[Node],
    rng: &mut impl Rng,
    distribution: &impl Distribution<[f64; 3]>,
) -> Vec<Node> {
    nodes
        .iter()
        .map(|node| {
            let [dx, dy, dz] = distribution.sample(rng);
            Node {
                x: node.x + dx,
                y: node.y + dy,
                z: node.z + dz,
                ..*node
            }
        })
        .collect()
}

struct ProductDistribution<D1, D2>(D1, D2);

impl<T1, T2, D1: Distribution<T1>, D2: Distribution<T2>> Distribution<(T1, T2)>
    for ProductDistribution<D1, D2>
{
    fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> (T1, T2) {
        (self.0.sample(rng), self.1.sample(rng))
    }
}

struct PolarDistribution<Angle, Radius>(Angle, Radius);

impl<Angle: Distribution<f64>, Radius: Distribution<f64>> Distribution<(f64, f64)>
    for PolarDistribution<Angle, Radius>
{
    fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> (f64, f64) {
        let angle = self.0.sample(rng);
        let radius = self.1.sample(rng);
        let (unit_x, unit_y) = angle.sin_cos();
        (unit_x * radius, unit_y * radius)
    }
}

struct SegmentedDistribution {
    points: Vec<(f64, f64)>,
}

impl SegmentedDistribution {
    fn new(points: Vec<(f64, f64)>) -> Self {
        assert_eq!(points.last().unwrap().1, 1.0);
        assert!(points.is_sorted_by_key(|point| point.0));
        assert!(points.is_sorted_by_key(|point| point.1));
        Self { points }
    }
}

impl Distribution<f64> for SegmentedDistribution {
    fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> f64 {
        let u: f64 = rng.sample(StandardUniform);
        match self
            .points
            .binary_search_by(|point| point.1.partial_cmp(&u).unwrap())
        {
            Ok(index) => self.points[index].0,
            Err(index) => match index.checked_sub(1) {
                Some(index) => {
                    // println!("u: {u}, points: {:?}, index: {index}", self.points);
                    let (x1, y1) = self.points[index];
                    let (x2, y2) = self.points[index + 1];
                    x1 + (x2 - x1) * (u - y1) / (y2 - y1)
                }
                None => self.points[0].0,
            },
        }
    }
}

#[tokio::main]
#[allow(unused)]
async fn main() {
    let Args {
        max_link_length,
        region: region_name,
    } = Args::parse();
    let max_link_length_km = max_link_length / 1000.0;

    println!("Starting region {}", region_name);
    let tiles_directory = format!("./tiles/{region_name}");
    let nodes_file = format!("./data/{region_name}.csv");

    let nodes = read_nodes(&nodes_file);

    println!("Loaded nodes");

    // empty region at first
    let mut region = TileRegion {
        x_min: i32::MAX,
        x_max: i32::MIN,
        y_min: i32::MAX,
        y_max: i32::MIN,
    };

    // expand the region to fit all nodes
    for node in &nodes {
        let position = node.position();
        let position: TileSpacePositionAcrossTiles = position.into();
        region.expand_to_include(position);
    }

    std::fs::create_dir_all(&tiles_directory).unwrap();

    let tile_availability = check_tile_availability(&tiles_directory, region);

    if !tile_availability.partial_tiles.is_empty() {
        let partial_tiles = tile_availability.partial_tiles.len();
        let delete = dialoguer::Confirm::new()
            .with_prompt(format!("Found {partial_tiles} partially downloaded tiles in {tiles_directory}, delete them?"))
            .interact()
            .unwrap();
        if delete {
            delete_partial_tiles(&tiles_directory, tile_availability.partial_tiles).await;
            println!("Deleted partially downloaded tiles")
        }
    }

    if tile_availability.missing_tiles.is_empty() {
        println!("All required tiles already in {tiles_directory}");
    } else {
        let missing_tiles = tile_availability.missing_tiles.len();
        let estimated_bytes = (missing_tiles as u64) * 16_000_000;
        let size = humansize::format_size(estimated_bytes, humansize::DECIMAL);
        let download = dialoguer::Confirm::new()
            .with_prompt(format!(
                "Missing {missing_tiles} tiles, download estimated {size}?"
            ))
            .interact()
            .unwrap();
        if download {
            println!("Downloading tiles to {tiles_directory}");
            download_tiles(&tiles_directory, tile_availability.missing_tiles).await;
            println!("Finished downloading tiles");
        } else {
            return;
        }
    }

    let mut rng = make_rng::<SmallRng>();
    // database horizontal error, normalized
    let radius_distribution_points = vec![(0.0, 0.25), (13.5, 0.82), (18.0, 0.95), (25.0, 1.0)];
    let radius_distribution = SegmentedDistribution::new(radius_distribution_points);
    // let radius_distribution = Normal::new(0.0, 0.0).unwrap();
    let vertical_distribution_points = vec![
        (0.0, 0.22),
        (2.0, 0.6),
        (4.0, 0.8),
        (5.0, 0.85),
        (10.0, 0.98),
        (15.0, 0.99),
        (25.0, 1.0),
    ];

    // for _ in 0..100 {
    //     println!("{}", radius_distribution.sample(&mut rng));
    // }
    // return;

    let horizontal_distribution =
        PolarDistribution(Uniform::new(0.0, TAU).unwrap(), radius_distribution);
    let vertical_distribution = ProductDistribution(
        SegmentedDistribution::new(vertical_distribution_points),
        Bernoulli::new(0.5).unwrap(),
    )
    .map(|(value, sign)| if sign { value } else { -value });
    // let vertical_distribution = Uniform::new_inclusive(0.0, 0.0).unwrap();
    let distribution = ProductDistribution(horizontal_distribution, vertical_distribution)
        .map(|((x, y), z)| [x, y, z]);
    for i in 0..=10 {
        let nodes = wobble_nodes(&nodes, &mut rng, &distribution);

        let node_indices_by_tile = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                (
                    TileSpacePositionAcrossTiles::from(node.position()).tile(),
                    index,
                )
            })
            .into_group_map();
        let mut node_terrain_heights = vec![0.0f32; nodes.len()];
        /*let mut positive_height_difference_sum = 0.0;
        let mut negative_height_difference_sum = 0.0;
        let mut positive_height_difference_count = 0;
        let mut negative_height_difference_count = 0;
        let mut no_height_difference_count = 0;*/
        for (tile_coordinates, node_indices) in node_indices_by_tile {
            if !region.contains(tile_coordinates) {
                continue;
            }
            let tile = load_tile(&tiles_directory, tile_coordinates);
            for node_index in node_indices {
                let node = &nodes[node_index];
                let position_across_tiles = TileSpacePositionAcrossTiles::from(node.position());
                let position_in_tile = position_across_tiles.position_in(tile_coordinates);
                let pixel_x = position_in_tile.x as usize;
                let pixel_y = position_in_tile.y as usize;
                let height = tile.map().get(pixel_x, pixel_y);
                node_terrain_heights[node_index] = height;
                /*let difference = node.z - height as f64;
                if difference > 0.0 {
                    positive_height_difference_sum += difference;
                    positive_height_difference_count += 1;
                } else if difference < 0.0 {
                    negative_height_difference_sum -= difference;
                    negative_height_difference_count += 1;
                } else {
                    no_height_difference_count += 1;
                }*/
            }
        }
        /*println!(
            "average positive height difference: {}",
            positive_height_difference_sum / positive_height_difference_count as f64
        );
        println!(
            "average negative height difference: {}",
            negative_height_difference_sum / negative_height_difference_count as f64
        );
        println!("positive differences: {positive_height_difference_count}");
        println!("negative differences: {negative_height_difference_count}");
        println!("no differences: {no_height_difference_count}");*/

        // let nodes = nodes
        //     .iter()
        //     .zip(&node_terrain_heights)
        //     .map(|(&node, &terrain_height)| {
        //         if node.z <= terrain_height as f64 {
        //             Node {
        //                 z: terrain_height as f64 + 2.0,
        //                 ..node
        //             }
        //         } else {
        //             node
        //         }
        //     })
        //     .collect::<Vec<_>>();

        let start = Instant::now();
        let rays = node_rays(&nodes, max_link_length_km).collect::<Vec<_>>();
        let ray_node_indices =
            node_ray_node_indices(&nodes, max_link_length_km).collect::<Vec<_>>();
        // println!(
        //     "collected {:?} rays in {:?} for {:?}",
        //     rays.len(),
        //     start.elapsed(),
        //     region_name
        // );

        let is_free = rays
            .iter()
            .map(|_| AtomicBool::new(true))
            .collect::<Vec<_>>();
        let start = Instant::now();

        let (total_tile_ray_count, checked_tile_ray_count) = region
            .par_coordinates()
            .progress_count(region.area() as u64)
            .map(|tile_coordinates| {
                (
                    tile_coordinates,
                    load_tile(&tiles_directory, tile_coordinates),
                )
            })
            .map(|(tile_coordinates, tile)| {
                let tile_rays = par_tile_rays_for_tile(
                    tile_coordinates,
                    rays.par_iter().map(|ray| ray.as_ray_2()),
                );

                tile_rays
                    .map(|(tile_ray, ray_index)| {
                        if is_free[ray_index].load(Ordering::Relaxed) == false {
                            // ray already intersects in other tile
                            // `1` is for counting the tile ray
                            // `0` indicates that this tile ray is not being checked
                            return (1, 0);
                        }

                        let whole_ray = &rays[ray_index];
                        // whole_ray coordinates are in tile space, where 1.0 is 1000 m
                        let whole_ray_length_in_meters = (whole_ray.diff_x * whole_ray.diff_x
                            + whole_ray.diff_y * whole_ray.diff_y)
                            .sqrt()
                            * 1_000.0;
                        let mut start_z = whole_ray.start_z + whole_ray.diff_z * tile_ray.start_t;
                        let mut end_z = whole_ray.start_z + whole_ray.diff_z * tile_ray.end_t;
                        start_z -= curvature_drop(tile_ray.start_t, whole_ray_length_in_meters);
                        end_z -= curvature_drop(tile_ray.end_t, whole_ray_length_in_meters);
                        let ray = tile_ray.ray.with_z(start_z, end_z - start_z);
                        let free = tile.is_line_free(ray);
                        if !free {
                            is_free[ray_index].store(false, Ordering::Relaxed);
                        }

                        // `1` is for counting the tile ray
                        // `1` indicates that this tile ray has been checked
                        (1, 1)
                    })
                    .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
            })
            .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1));

        let duration = start.elapsed();
        let free_count = is_free
            .iter()
            .filter(|free| free.load(Ordering::Relaxed))
            .count();
        let total_count = is_free.len();
        let whole_ray_count = rays.len();
        println!(
            "[{i}] {:.2}% free",
            free_count as f64 / total_count as f64 * 100.0
        );

        // check if there are free lines with buried endpoints (there aren't)
        /*for (ray_index, &(first_node_index, second_node_index)) in ray_node_indices.iter().enumerate() {
            let ray = rays[ray_index];
            let free = is_free[ray_index].load(Ordering::Relaxed);
            for node_index in [first_node_index, second_node_index] {
                let node = nodes[node_index];
                let terrain_z = node_terrain_heights[node_index];
                let buried = node.z < terrain_z as f64;
                if buried && free {
                    println!("first: {:?}", TileSpacePositionAcrossTiles::from(nodes[first_node_index].position()));
                    println!("second: {:?}", TileSpacePositionAcrossTiles::from(nodes[second_node_index].position()));
                    println!("node z: {}; terrain z: {}", node.z, terrain_z);
                    println!("ray: {:?}", ray);
                    exit(0);
                }
            }
        }*/

        // println!(
        //     "{:.2}% free ({free_count} of {total_count})",
        //     free_count as f64 / total_count as f64 * 100.0
        // );
        // println!(
        //     "{:.2} tile rays checked per ray",
        //     checked_tile_ray_count as f64 / whole_ray_count as f64
        // );
        // println!(
        //     "{:.2} million tile rays checked per second",
        //     checked_tile_ray_count as f64 / duration.as_secs_f64() / 1e6
        // );
        // println!(
        //     "{:.2}% of tile rays checked ({checked_tile_ray_count} of {total_tile_ray_count})",
        //     checked_tile_ray_count as f64 / total_tile_ray_count as f64 * 100.0
        // );
        // println!("took {:?}", duration);

        // export results
        // export_results(&region_name, max_link_length_km, &nodes, &is_free).await;
    }
}

#[allow(unused)]
async fn export_results(
    region_name: &str,
    max_link_length_km: f64,
    nodes: &[Node],
    is_free: &[AtomicBool],
) {
    type RayData = (u32, u32, f64);

    let ray_data = node_pairs(&nodes).filter_map(|(first_node, second_node)| {
        let ray = node_ray(first_node, second_node, max_link_length_km)?;
        let ray = ray.as_ray_2();
        let length_km = (ray.diff_x * ray.diff_x + ray.diff_y * ray.diff_y).sqrt();
        let length = length_km * 1000.0;
        Some((first_node.database_line, second_node.database_line, length))
    });

    let mut clear = Vec::new();
    let mut blocked = Vec::new();
    for (index, data) in ray_data.enumerate() {
        let is_free = is_free[index].load(Ordering::Relaxed);
        if is_free {
            clear.push(data);
        } else {
            blocked.push(data);
        }
    }

    fn write_ray_data(mut out: impl Write, data: impl Iterator<Item = RayData>) -> io::Result<()> {
        for (first_node, second_node, length) in data {
            writeln!(out, "{first_node},{second_node},{length}")?;
        }
        Ok(())
    }

    let export_directory = format!("./results/{region_name}");

    create_dir_all(&export_directory).await.unwrap();

    let clear_file = File::create(format!("{export_directory}/clear.csv")).unwrap();
    let blocked_file = File::create(format!("{export_directory}/blocked.csv")).unwrap();

    write_ray_data(BufWriter::new(clear_file), clear.into_iter()).unwrap();
    write_ray_data(BufWriter::new(blocked_file), blocked.into_iter()).unwrap();

    println!("Wrote results to {export_directory}");
}

//! `prof <inflate|deflate> <level> <file>`: one operation, for a profiler.
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let level: u8 = a[2].parse().unwrap();
    let data = std::fs::read(&a[3]).unwrap();
    match a[1].as_str() {
        "deflate" => {
            let p = giong_flate::deflate(&data, level);
            println!("{}", p.len());
        }
        "mdeflate" => {
            let p = miniz_oxide::deflate::compress_to_vec(&data, level);
            println!("{}", p.len());
        }
        "inflate" => {
            let p = miniz_oxide::deflate::compress_to_vec(&data, level);
            let mut n = 0;
            for _ in 0..3 {
                n += giong_flate::inflate(&p, data.len()).unwrap().len();
            }
            println!("{n}");
        }
        _ => panic!(),
    }
}

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, create_dir_all},
    io::{BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write},
};

use camino::{Utf8Path, Utf8PathBuf};
use color_eyre::eyre::Result;

use clap::Parser;
use flate2::{Compression, read::{GzEncoder, ZlibEncoder}};
use serde::{Deserialize, Serialize};
use zstd::{Decoder, decode_all, dict::DecoderDictionary};

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// The input file path
    input_file: Utf8PathBuf,

    /// The output world directory
    world_dir: Utf8PathBuf,
}

struct Dictionaries<'a> {
    mca_dict: DecoderDictionary<'a>,
    nbt_dict: DecoderDictionary<'a>,
    etc_dict: DecoderDictionary<'a>,
}

fn decompress_folder(
    folder: &Folder,
    path: &Utf8Path,
    dictionaries: &Dictionaries,
    file: &mut BufReader<File>,
) -> Result<()> {
    create_dir_all(path)?;
    for (name, entry) in &folder.etc_files {
        if entry.length == 0 {
            fs::write(path.join(name), [])?;
            continue;
        }
        file.seek(SeekFrom::Start(entry.offset))?;
        let mut out = File::create_new(path.join(name))?;
        if entry.compressed {
            let mut decoder =
                Decoder::with_prepared_dictionary(file.take(entry.length), &dictionaries.etc_dict)?;
            std::io::copy(&mut decoder, &mut out)?;
        } else {
            std::io::copy(&mut file.take(entry.length), &mut out)?;
        }
    }

    for (name, entry) in &folder.nbt_files {
        file.seek(SeekFrom::Start(entry.offset))?;
        let mut decoder =
            Decoder::with_prepared_dictionary(file.take(entry.length), &dictionaries.nbt_dict)?;
        let mut out = File::create_new(path.join(name))?;
        if entry.compressed {
            let mut encoder = GzEncoder::new(decoder, Compression::fast());
            std::io::copy(&mut encoder, &mut out)?;
        } else {
            std::io::copy(&mut decoder, &mut out)?;
        }
    }

    let mut regions = BTreeSet::new();

    for &(x, z) in folder.chunks.keys() {
        regions.insert((x >> 5, z >> 5));
    }

    for (region_x, region_z) in regions {
        let mut out = BufWriter::new(File::create_new(path.join(format!("r.{region_x}.{region_z}.mca")))?);

        out.write_all(&[0u8; 8192])?;

        let mut header = Cursor::new([0u8; 8192]);

        let mut off = 2;
        for sub_z in 0..32 {
            for sub_x in 0..32 {
                let x = (region_x * 32) + sub_x;
                let z = (region_z * 32) + sub_z;
                let i = (sub_x + (sub_z * 32)) as usize;
                if let Some(chunk) = folder.chunks.get(&(x, z)) {
                    header.seek(SeekFrom::Start((i as u64 * 4) + 2048))?;
                    header.write_all(&chunk.timestamp.to_be_bytes())?;
                    if chunk.length > 0 && chunk.offset > 0 {
                        file.seek(SeekFrom::Start(chunk.offset))?;
                        let decoder =
                            Decoder::with_prepared_dictionary(file.take(chunk.length), &dictionaries.mca_dict)?;
                        let mut encoder: ZlibEncoder<Decoder<'_, std::io::Take<&mut BufReader<File>>>> = ZlibEncoder::new(decoder, Compression::fast());
                        let mut buf = Vec::new();
                        encoder.read_to_end(&mut buf)?;
                        if (buf.len() + 5) > (255 * 4096) {
                            fs::write(path.join(format!("c.{x}.{z}.mcc")), &buf)?;
                            out.write_all(&[0u8, 0u8, 0u8, 1u8, 2u8])?;
                            out.write_all(&[0u8; 4091])?;
                            header.seek(SeekFrom::Start(i as u64 * 4))?;
                            header.write_all(&u32::to_be_bytes(((off as u32) << 8) + 1))?;
                            off += 1;
                        } else {
                            out.write_all(&u32::to_be_bytes(buf.len() as u32 + 1))?;
                            out.write_all(&[2u8])?;
                            out.write_all(&buf)?;
                            static PADDING: &[u8] = &[0u8; 4096];
                            if ((buf.len() + 5) % 4096) != 0 {
                                out.write_all(&PADDING[((buf.len() + 5) % 4096)..])?;
                            }
                            header.seek(SeekFrom::Start(i as u64 * 4))?;
                            header.write_all(&u32::to_be_bytes(((off as u32) << 8) + ((buf.len() + 5).div_ceil(4096) as u32)))?;
                            off += (buf.len() + 5).div_ceil(4096) as u64;
                        }
                    }
                }
            }
        }
        out.flush()?;
        out.seek(SeekFrom::Start(0))?;
        out.write_all(&header.into_inner())?;
        out.flush()?;
    }

    for (name, entry) in &folder.subdirectories {
        decompress_folder(entry, &path.join(name), dictionaries, file)?;
    }
    Ok(())
}

fn main() -> Result<()> {
    color_eyre::install()?;
    let cli = Cli::parse();

    let mut file = BufReader::new(File::open(cli.input_file)?);
    file.seek(SeekFrom::End(-8))?;
    let mut buf = [0u8; 8];
    file.read_exact(&mut buf)?;
    let len = u64::from_le_bytes(buf);
    file.seek(SeekFrom::End(-8 - (len as i64)))?;
    let mut taken = file.take(len);
    let trailer: RegolithTrailer = postcard::from_bytes(&decode_all(&mut taken)?)?;
    file = taken.into_inner();

    let mca_dict = DecoderDictionary::copy(&trailer.mca_dict);
    let nbt_dict = DecoderDictionary::copy(&trailer.nbt_dict);
    let etc_dict = DecoderDictionary::copy(&trailer.etc_dict);

    decompress_folder(
        &trailer.fs,
        &cli.world_dir,
        &Dictionaries {
            mca_dict,
            nbt_dict,
            etc_dict,
        },
        &mut file,
    )?;

    Ok(())
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Chunk {
    timestamp: u32,
    offset: u64,
    length: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Entry {
    compressed: bool,
    offset: u64,
    length: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
struct Folder {
    chunks: BTreeMap<(i32, i32), Chunk>,
    nbt_files: BTreeMap<String, Entry>,
    etc_files: BTreeMap<String, Entry>,
    subdirectories: BTreeMap<String, Folder>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct RegolithTrailer {
    mca_dict: Vec<u8>,
    nbt_dict: Vec<u8>,
    etc_dict: Vec<u8>,
    fs: Folder,
}

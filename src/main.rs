fn main() {
    std::process::exit(whisperer::cli::main(std::env::args().skip(1).collect()));
}

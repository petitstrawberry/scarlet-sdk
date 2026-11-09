fn main() {
    scarlet_modules::force_link();
    assert_eq!(scarlet_modules::scarlet::value(), 7);
    println!("kernel/module fixture linked");
}

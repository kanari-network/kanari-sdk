#[allow(unused_field)]
module tester::gas_meter_save_object_e2e {

    use kanari_system::object::UID;

    struct Blob has key, store {
        id: UID,
        data: vector<u8>
    }

    public entry fun mutate_blob(blob: &mut Blob, data: vector<u8>) {
        blob.data = data;
    }

}